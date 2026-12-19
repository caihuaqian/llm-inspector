# LLM Inspector 测试版（Intel Mac）

- 版本 0.30.7，Intel（x86_64），macOS 12 及以上。Intel Mac 上最高是 macOS 26，所以 26 也能装。
- **苹果芯片（M 系列）的机器不能用这个包。**
- 这是开发测试版：没有经过 Apple 签名和公证。

## 装之前先知道这件事

这个应用靠一个系统扩展来抓流量。扩展没有经过 Apple 审批，所以你的 Mac 必须先允许"开发者模式"的系统扩展。
这通常要求先**关闭 SIP（系统完整性保护）**，会降低系统的安全防护。不愿意关的话请不要装，装了也用不了。

不想关 SIP 也可以帮上忙：告诉我你卡在哪一步、系统提示了什么，这些信息同样有用。

## 安装

1. **开系统扩展的开发者模式**。终端里执行：

   ```bash
   sudo systemextensionsctl developer on
   ```

   如果它报错、提示需要先关 SIP，再做这一步（一次性，要进恢复模式）：
   关机 → 开机时按住 `Command + R` → 菜单"实用工具" → "终端" → 执行 `csrutil disable` → 重启。
   重启后再执行一遍上面那条命令。

2. **安装**：打开 DMG，把 `LLM-Inspector.app` 拖进"应用程序"。

3. **打开**。第一次会被系统拦下（未经 Apple 验证）：
   系统设置 → 隐私与安全性 → 拉到底，会看到"已阻止使用 LLM-Inspector" → 点**仍要打开**。

   找不到那个按钮的话，在终端执行这一条，再双击打开：

   ```bash
   xattr -dr com.apple.quarantine /Applications/LLM-Inspector.app
   ```

4. **批准扩展**。应用启动后会请求安装它的系统扩展：
   系统设置 → 通用 → 登录项与扩展 → 找到 "LLM Inspector" 的待批准项 → **允许**。

   中途如果弹出"允许添加 VPN 配置"，点允许。它不是翻墙工具，这是透明代理在系统里的登记形式。

5. 接下来按应用界面里的引导操作（信任它自己的根证书、选择要监测哪些应用）。

## 出问题时请发回这些

都在 `~/.llm-inspector/` 里（在访达里按 `Command + Shift + G`，粘贴这个路径）：

- `host.log`、`extension.log`
- `capture-status.json`、`runtime-config.json`
- 系统信息：`system_profiler SPSoftwareDataType SPHardwareDataType > ~/Desktop/sysinfo.txt`

再加上你当时的操作和看到的现象。**不要发 `traces.sqlite` 和 `blobs` 文件夹**：那是抓到的完整对话内容。

## 卸载和恢复

1. 退出 LLM Inspector。
2. 终端执行：

   ```bash
   sudo systemextensionsctl uninstall - dev.llminspector.app.network-extension
   ```

3. 把 `LLM-Inspector.app` 拖进废纸篓。数据在 `~/.llm-inspector/`，想清掉就一起删。
4. 把"安装"第 1 步做过的事改回去：

   ```bash
   sudo systemextensionsctl developer off
   ```

   关过 SIP 的话：进恢复模式，终端里执行 `csrutil enable`，重启。
5. 如果在"安装"第 5 步信任过它的根证书：打开"钥匙串访问" → 登录钥匙串 → 找到 `llm-inspector CA` → 删除。
