"""Exercise the actual NSIS driver macros with a stand-in helper. No service or PnP writes."""
import os
from pathlib import Path
import subprocess
import tempfile

NSIS = Path(os.environ["LOCALAPPDATA"]) / "tauri/NSIS"
ROOT = Path(__file__).resolve().parents[2] / "src-tauri"

FAKE = r'''
Unicode true
SilentInstall silent
RequestExecutionLevel user
OutFile "calabi-vdd-ctl.exe"
!include "FileFunc.nsh"
Section
  ${GetParameters} $0
  ReadEnvStr $1 "VDD_TRACE"
  FileOpen $2 "$1" a
  FileSeek $2 0 END
  FileWrite $2 "$0$\r$\n"
  FileClose $2
  ReadEnvStr $3 "VDD_RC"
  SetErrorLevel $3
SectionEnd
'''

HARNESS = r'''
Unicode true
SilentInstall silent
SilentUnInstall silent
RequestExecutionLevel user
OutFile "fixture.exe"
!include "LogicLib.nsh"
!define CALABI_NSIS_HOOK_FIXTURE 1
!include "${HOOKS}"
Var UpdateMode
Var ReinstallPageCheck
!define PRODUCTNAME "Calabi fixture"
!define VERSION "test"
!define UNINSTKEY "Software\CalabiNsisHookTest"
!addplugindir "${NSISDIR}\Plugins\x86-unicode\additional"
LoadLanguageFile "${NSISDIR}\Contrib\Language files\English.nlf"
!include "${LANG_FILE}"
Section
  StrCpy $INSTDIR "$EXEDIR"
  !insertmacro CALABI_VDD install
  WriteUninstaller "$EXEDIR\remove.exe"
SectionEnd
Section "Uninstall"
  ReadEnvStr $UpdateMode "VDD_UPDATE"
  !insertmacro CALABI_VDD_PREUNINSTALL
SectionEnd
'''


def run(work, exe, *args, rc=0, **env):
    result = subprocess.run([exe, *args], cwd=work, env={**os.environ, **env},
                            creationflags=subprocess.CREATE_NO_WINDOW, timeout=40)
    if result.returncode != rc:
        raise RuntimeError(f"{exe} returned {result.returncode}, expected {rc}")


def main():
    with tempfile.TemporaryDirectory(prefix="Calabi-IDD-") as folder:
        work = Path(folder)
        compiler = NSIS / "Bin/makensis.exe"
        if not compiler.exists():
            compiler = NSIS / "makensis.exe"
        for ext in ("inf", "dll", "cat"):
            (work / f"CalabiVirtualDisplay.{ext}").write_bytes(b"fixture")
        for name, text in [("fake", FAKE), ("fixture", HARNESS)]:
            source = work / (name + ".nsi")
            source.write_text(text, encoding="utf-8")
            run(work, compiler, "/V1", f"/DCALABI_VDD_DIR={work}",
                f"/DHOOKS={ROOT / 'nsis-hooks.nsh'}",
                f"/DLANG_FILE={ROOT / 'nsis-languages/English.nsh'}", source)
        log = work / "trace.txt"
        env = {"VDD_TRACE": str(log), "VDD_RC": "0"}
        run(work, work / "fixture.exe", **env)
        run(work, work / "fixture.exe", **env)
        run(work, work / "remove.exe", "/S", f"_?={work}", rc=8,
            VDD_UPDATE="0", VDD_TRACE=str(log), VDD_RC="1")
        assert (work / "vdd-install-error.log").exists()
        for update in ("1", "0"):
            run(work, work / "remove.exe", "/S", f"_?={work}", VDD_UPDATE=update, **env)
        actions = log.read_text(encoding="mbcs").splitlines()
        assert len(actions) == 4 and actions[2:] == ["uninstall", "uninstall"], actions
        assert not (work / "vdd-install-error.log").exists()
        assert all(x.startswith('install "') and x.endswith('CalabiVirtualDisplay.inf"') for x in actions[:2])
        run(work, work / "fixture.exe", rc=8, VDD_TRACE=str(log), VDD_RC="1")
        assert (work / "vdd-install-error.log").exists()
        # Exercise the lab branch with no real certificate, registry or driver.
        (work / "CalabiLocalTest.cer").write_bytes(b"fixture")
        (work / "test-driver-setup.ps1").write_text(
            'param($Action,$Fingerprint)\n'
            'Add-Content -LiteralPath $env:VDD_TRACE -Encoding Ascii -Value $Action\n'
            'exit ([int]$env:VDD_RC)\n', encoding="ascii")
        run(work, compiler, "/V1", f"/DCALABI_VDD_DIR={work}",
            "/DCALABI_TEST_VDD_SHA256=" + "A" * 64,
            f"/DHOOKS={ROOT / 'nsis-hooks.nsh'}",
            f"/DLANG_FILE={ROOT / 'nsis-languages/English.nsh'}", work / "fixture.nsi")
        log.unlink()
        for result in ("10", "1", "0"):
            run(work, work / "fixture.exe", VDD_TRACE=str(log), VDD_RC=result)
            assert (work / "vdd-disabled.log").exists() == (result != "0")
        run(work, work / "remove.exe", "/S", f"_?={work}", VDD_UPDATE="0", **env)
        assert log.read_text(encoding="ascii").splitlines() == ["Try", "Try", "Try", "Remove"]
        print("PASS production hooks, test silent refusal, fallback, recovery and uninstall")


if __name__ == "__main__":
    main()
