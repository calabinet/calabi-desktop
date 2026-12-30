# 受管 Mac 的隐私权限预授权 / Pre-approving privacy permissions on managed Macs

`calabi-remote-agent.mobileconfig` 是给企业管理工具（Jamf、Intune、Kandji 等）用的模板，对应 Calabi 的 Mac 无人值守远程控制。

This is a template for MDM tools. It covers the agent application `net.calabi.remote-agent` inside Calabi.app.

## 它能做什么、不能做什么 / What it does and does not do

| 权限 / Permission | 描述文件能做的 / What the profile can do | Mac 上还要做什么 / Still needed on the Mac |
| --- | --- | --- |
| 辅助功能 Accessibility | 静默允许 / silently allow | 无 / nothing |
| 发送事件 PostEvent | 静默允许 / silently allow | 无 / nothing |
| 屏幕录制 Screen Recording | **不能授予**，只能让标准用户自己批准 / cannot grant; only lets a standard user approve | 本机用户点一次 / one approval by the person at the Mac |
| 输入监控 Input Monitoring | **不能授予**，只能让标准用户自己批准 / cannot grant; only lets a standard user approve | 本机用户点一次 / one approval by the person at the Mac |

这是苹果对隐私授权描述文件的限制，不是 Calabi 的。所以**受管 Mac 也要有人在本机批准一次**屏幕录制和输入监控；描述文件省掉的是另外两项，以及「标准用户没有管理员密码就批准不了」这个障碍。

These are Apple's limits on the privacy payload. A managed Mac still needs one approval at the Mac for Screen Recording and Input Monitoring.

可以在 Mac 上运行 `calabi mac-remote check` 查看三项权限状态，运行 `calabi mac-remote grant` 登记应用并打开对应的系统设置页。

## 部署前 / Before deploying

1. 把模板里每一处 `__TEAM_ID__` 换成签名 Calabi.app 的 Apple Developer Team ID。
2. 开发版（自签证书）的构建不满足上面的 Developer ID 要求；要给开发版授权，把 `CodeRequirement` 换成证书叶哈希形式：
   `identifier "net.calabi.remote-agent" and certificate leaf = H"<证书 SHA-1 十六进制>"`。
3. 重新生成每个 `PayloadUUID`（模板里的是示例值）。
4. 用 `plutil -lint calabi-remote-agent.mobileconfig` 检查格式。
5. 描述文件的 `CodeRequirement` 要与安装包里实际签名一致；换签名证书后授权会失效，须同步更新。
