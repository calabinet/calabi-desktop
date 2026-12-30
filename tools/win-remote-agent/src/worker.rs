//! One in-flight frame per generation. All COM objects owned by the MFT are
//! created and dropped on its worker. The control loop never joins a stuck driver.
use crate::capture::CapturedFrame;
use crate::encoder::{self, EncodedPacket, EncoderParams};
use crate::protocol::{codec_id_for_name, VideoConfig};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc::{sync_channel, Receiver, SyncSender, TryRecvError},
    Arc,
};
use std::time::{Duration, Instant};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

static WORKERS: AtomicUsize = AtomicUsize::new(0);

// Do not run MFShutdown concurrently with a worker still inside a driver.
// A stuck driver is reclaimed when this single-session process exits.
pub fn wait_for_shutdown() -> bool {
    let deadline = Instant::now() + Duration::from_millis(250);
    while WORKERS.load(Ordering::Acquire) != 0 {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

struct Lease;
impl Drop for Lease {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}
struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

pub struct Job {
    pub frame: Arc<CapturedFrame>,
    pub pts: u64,
    pub key: bool,
    pub bitrate: u32,
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    Init(String),
    InitTimeout,
    Encode(String),
    EncodeTimeout,
    FirstFrameTimeout,
    NoOutput,
    WorkerExited,
    WorkerLimit,
    Spawn(String),
    QueueFull,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Encode(message)
    }
}

impl Failure {
    pub fn code(&self, ready: bool) -> &'static str {
        match self {
            Self::WorkerLimit | Self::Spawn(_) => "encoder_resource_exhausted",
            _ if ready => "encoder_runtime_failed",
            _ => "encoder_init_failed",
        }
    }
}

const INIT_TIMEOUT: Duration = Duration::from_secs(4);
pub const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
pub const FRAME_TIMEOUT: Duration = Duration::from_millis(1500);

fn reserve(count: &AtomicUsize) -> Result<(), Failure> {
    count
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < 4).then_some(n + 1)
        })
        .map(|_| ())
        .map_err(|_| Failure::WorkerLimit)
}

pub enum Event {
    Ready(VideoConfig),
    Output(Option<EncodedPacket>),
    Failed(Failure),
}

pub struct Worker {
    pub src: (u32, u32),
    pub config: VideoConfig,
    pub ready: bool,
    pub pending: Option<Instant>,
    first: Option<Job>,
    first_started: Option<Instant>,
    submit_failure: Option<Failure>,
    jobs: SyncSender<Job>,
    events: Receiver<Event>,
}

impl Worker {
    pub fn start(cfg: VideoConfig, first: Job, seconds: f64) -> Result<Self, Failure> {
        let frame = &first.frame;
        // Bound orphaned drivers, even across repeated selection changes.
        reserve(&WORKERS)?;
        let lease = Lease;
        let (jobs, rx) = sync_channel::<Job>(1);
        let (tx, events) = sync_channel(2);
        let src = (frame.width, frame.height);
        let desktop = frame.texture.clone();
        let config = cfg.clone();
        std::thread::Builder::new()
            .name("remote-encoder".into())
            .spawn(move || {
                let _lease = lease;
                let run = || -> Result<(), Failure> {
                    unsafe {
                        CoInitializeEx(None, COINIT_MULTITHREADED)
                            .ok()
                            .map_err(|e| Failure::Init(e.to_string()))?;
                    }
                    let _com = Com;
                    let params = EncoderParams {
                        codec: &cfg.codec,
                        profile: &cfg.profile,
                        src_width: src.0,
                        src_height: src.1,
                        width: cfg.width,
                        height: cfg.height,
                        fps: cfg.fps,
                        bitrate: cfg.bitrate,
                        keyframe_seconds: seconds,
                    };
                    let (backend, mut enc) =
                        encoder::open(&params, desktop.as_ref()).map_err(Failure::Init)?;
                    crate::log_agent_line(&format!(
                        "encoder: {backend} {} {}x{}@{}",
                        cfg.codec, cfg.width, cfg.height, cfg.fps
                    ));
                    let mut bitrate = cfg.bitrate;
                    let actual = VideoConfig {
                        codec_id: codec_id_for_name(&cfg.codec),
                        ..cfg
                    };
                    if tx.send(Event::Ready(actual)).is_err() {
                        return Ok(());
                    }
                    let mut first_output = true;
                    while let Ok(job) = rx.recv() {
                        if bitrate != job.bitrate {
                            bitrate = job.bitrate;
                            enc.set_bitrate(bitrate);
                        }
                        let pkt = enc.encode_frame(&job.frame, job.pts, job.key, first_output)?;
                        if pkt.as_ref().is_some_and(|p| p.keyframe) {
                            first_output = false;
                        }
                        if tx.send(Event::Output(pkt)).is_err() {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(err) = run() {
                    let _ = tx.send(Event::Failed(err));
                }
            })
            .map_err(|e| Failure::Spawn(e.to_string()))?;
        Ok(Self {
            src,
            config,
            ready: false,
            first: Some(first),
            first_started: None,
            submit_failure: None,
            pending: Some(Instant::now()),
            jobs,
            events,
        })
    }

    pub fn submit(&mut self, job: Job) {
        self.pending = Some(Instant::now());
        if let Err(err) = self.jobs.try_send(job) {
            use std::sync::mpsc::TrySendError;
            self.submit_failure = Some(match err {
                TrySendError::Full(_) => Failure::QueueFull,
                TrySendError::Disconnected(_) => match self.events.try_recv() {
                    Ok(Event::Failed(reason)) => reason,
                    _ => Failure::WorkerExited,
                },
            });
        }
    }

    pub fn awaiting_first_frame(&self) -> bool {
        self.first_started.is_some()
    }
    pub fn first_frame_timeout(&self) -> Option<Failure> {
        self.first_started
            .filter(|t| t.elapsed() >= FIRST_FRAME_TIMEOUT)
            .map(|_| Failure::FirstFrameTimeout)
    }

    pub fn poll(&mut self) -> Option<Event> {
        let since = self.pending?;
        if let Some(reason) = self.submit_failure.take() {
            return Some(Event::Failed(reason));
        }
        match self.events.try_recv() {
            Ok(Event::Ready(cfg)) => {
                self.ready = true;
                let Some(first) = self.first.take() else {
                    return Some(Event::Failed(Failure::WorkerExited));
                };
                self.submit(first);
                self.first_started = self.pending;
                Some(Event::Ready(cfg))
            }
            Ok(ev) => {
                if matches!(&ev, Event::Output(Some(pkt)) if pkt.keyframe) {
                    self.first_started = None;
                }
                self.pending = None;
                Some(ev)
            }
            Err(TryRecvError::Disconnected) => Some(Event::Failed(Failure::WorkerExited)),
            Err(TryRecvError::Empty) => {
                let failure = if !self.ready {
                    (since.elapsed() >= INIT_TIMEOUT).then_some(Failure::InitTimeout)
                } else if let Some(started) = self.first_started {
                    (started.elapsed() >= FIRST_FRAME_TIMEOUT).then_some(Failure::FirstFrameTimeout)
                } else {
                    (since.elapsed() >= FRAME_TIMEOUT).then_some(Failure::EncodeTimeout)
                };
                failure.map(Event::Failed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn job() -> Job {
        Job {
            frame: Arc::new(CapturedFrame {
                width: 1280,
                height: 720,
                texture: None,
                bgra: vec![],
                row_pitch: 0,
            }),
            pts: 0,
            key: true,
            bitrate: 4000000,
        }
    }
    fn fixture() -> (Worker, Receiver<Job>, SyncSender<Event>) {
        let (jobs, rx) = sync_channel(1);
        let (tx, events) = sync_channel(2);
        let config = VideoConfig {
            codec: "hevc".into(),
            codec_id: 2,
            profile: "main".into(),
            generation: 4,
            width: 1280,
            height: 720,
            fps: 30,
            bitrate: 4000000,
            bit_depth: 8,
            chroma: "420".into(),
            low_latency: true,
        };
        let worker = Worker {
            src: (1280, 720),
            config,
            ready: true,
            first: None,
            first_started: None,
            submit_failure: None,
            pending: Some(Instant::now()),
            jobs,
            events,
        };
        (worker, rx, tx)
    }

    #[test]
    fn stalled_worker_cannot_block_the_control_loop() {
        let (mut worker, _rx, _tx) = fixture();
        assert!(worker.poll().is_none());
        worker.pending = Some(Instant::now() - Duration::from_secs(3));
        assert!(matches!(
            worker.poll(),
            Some(Event::Failed(Failure::EncodeTimeout))
        ));
    }

    #[test]
    fn initialization_must_finish_before_the_first_job() {
        let (mut w, rx, tx) = fixture();
        w.ready = false;
        w.first = Some(job());
        w.pending = Some(Instant::now() - Duration::from_secs(3));
        assert!(w.poll().is_none());
        assert!(rx.try_recv().is_err());
        tx.send(Event::Ready(w.config.clone())).unwrap();
        assert!(matches!(w.poll(), Some(Event::Ready(_))));
        assert!(rx.try_recv().is_ok());
        assert!(w.poll().is_none());
        w.first_started = Some(Instant::now() - FIRST_FRAME_TIMEOUT);
        assert_eq!(w.first_frame_timeout(), Some(Failure::FirstFrameTimeout));
        assert!(matches!(
            w.poll(),
            Some(Event::Failed(Failure::FirstFrameTimeout))
        ));
    }

    #[test]
    fn real_worker_reports_fast_init_failure_without_a_job_send() {
        let (f, _, _) = fixture();
        let cfg = VideoConfig {
            codec: "test-unsupported".into(),
            ..f.config
        };
        let mut worker = Worker::start(cfg, job(), 1.0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(event) = worker.poll() {
                assert!(matches!(event, Event::Failed(Failure::Init(_))));
                assert!(!worker.ready);
                assert!(worker.first.is_some());
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn immediate_init_error_survives_disconnection() {
        let (mut w, rx, tx) = fixture();
        w.ready = false;
        w.first = Some(job());
        tx.send(Event::Failed(Failure::Init("activation".into())))
            .unwrap();
        drop(rx);
        drop(tx);
        assert!(matches!(w.poll(),Some(Event::Failed(Failure::Init(s))) if s=="activation"));
        assert!(!w.ready);
    }

    #[test]
    fn submit_keeps_original_failure_and_distinguishes_full_queue() {
        let (mut w, rx, tx) = fixture();
        w.submit(job());
        w.submit(job());
        assert!(matches!(w.poll(), Some(Event::Failed(Failure::QueueFull))));
        tx.send(Event::Failed(Failure::Encode("original".into())))
            .unwrap();
        drop(rx);
        w.submit(job());
        assert!(matches!(w.poll(),Some(Event::Failed(Failure::Encode(s))) if s=="original"));
        w.submit(job());
        assert!(matches!(
            w.poll(),
            Some(Event::Failed(Failure::WorkerExited))
        ));
    }

    #[test]
    fn limit_and_deadlines_are_not_codec_errors() {
        let count = AtomicUsize::new(3);
        reserve(&count).unwrap();
        assert_eq!(reserve(&count), Err(Failure::WorkerLimit));
        assert_eq!(count.load(Ordering::Acquire), 4);
        assert_eq!(
            Failure::WorkerLimit.code(false),
            "encoder_resource_exhausted"
        );
        let (mut w, _rx, _tx) = fixture();
        w.ready = false;
        w.pending = Some(Instant::now() - INIT_TIMEOUT);
        assert!(matches!(
            w.poll(),
            Some(Event::Failed(Failure::InitTimeout))
        ));
    }
}
