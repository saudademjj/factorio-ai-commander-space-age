# Factorio AI Commander Windows 启动器

[English](WINDOWS_LAUNCHER.md) · **简体中文** · [繁體中文](WINDOWS_LAUNCHER.zh-TW.md)

完整解压 Windows x64 ZIP，在已安装 Factorio 2.1 的 Windows 电脑上双击 `fai-launcher.exe`。启动器和 Agent 都是原生程序。
配方求解优先使用本机已安装且授权可用的 COPT 8，否则自动改用内置的 HiGHS，无需额外安装。

启动器界面目前使用繁体中文。下文用「」标出界面上的原文，方便你找到对应的选项、输入框和按钮。

你可以[在这台电脑上开服](#在这台电脑上开服)，也可以[连接已有服务器](#连接已有服务器)。

## 在这台电脑上开服

1. 在「啟動方式」中选择「在此 Windows 開服並啟動 Agent」。确认「Factorio 程式」里自动检测到的 `factorio.exe`，也可以点「瀏覽…」手动选择。
2. 在「DeepSeek API Key」、「Gemini API Key」或「Claude API Key」中任选一个填入密钥（三个输入框填哪一个就用哪一个，其余两个留空）。勾选「记住密钥与 RCON 密码（仅限当前 Windows 账号，三个 API 填哪个用哪个）」后，同一 Windows 账号下次可以直接启动。密钥使用 Windows 用户范围的 DPAPI 加密。
3. 可以在「來源存檔」中选择已有的存档 ZIP。第一次使用时，启动器会将存档复制到自己的数据目录，之后继续使用这份副本。留空会新建地图。如果存档还需要其他模组，在「其他模組清單」中选择这些模组所在目录里的 `mod-list.json`。根据存档是否使用《太空时代》设置「啟用 Space Age」。
4. 点「啟動伺服器與 Agent」。窗口显示就绪后，点「加入遊戲」会启动本机的 Factorio，使用与服务器相同版本的模组。其他玩家使用相同版本的 Factorio 和模组，在游戏的多人游戏菜单里直接连接，输入这台电脑的地址和游戏 UDP 端口。
5. 在游戏聊天框输入 `@ai`、一个空格，再输入你的指令。点「停止」会停止 Agent，并让本机服务器保存存档后正常关闭。

启动器会在自己的服务器目录中启用随包附带的 AI Bridge 0.2.8。本机 RCON 只监听 `127.0.0.1`。
「遊戲 UDP 埠」默认为 `34197`，「本機 RCON 埠」默认为 `27015`，都可以在窗口里修改。

## 连接已有服务器

1. 在「啟動方式」中选择「連接已有伺服器，只啟動 Agent」，填写「主機名稱／IP」、「RCON TCP 埠」和「RCON 密碼」，并在「DeepSeek API Key」、「Gemini API Key」或「Claude API Key」中任选一个填入密钥。
2. 服务器可以运行在 Windows 或其他平台上，需要运行 Factorio 2.1 并加载 AI Bridge 0.2.8。启动器所在的 Windows 电脑必须能访问服务器的 RCON 端口，例如通过局域网、私有网络或已有的 SSH 隧道。服务器管理员可以把 ZIP 里的 `mod/factorio_ai_bridge` 复制到服务器的模组目录，启用后再加载存档。
3. 点「連接伺服器並啟動 Agent」。启动器会检查模组版本，然后启动 Agent。在这种模式下，点「停止」只会停止本机的 Agent。
4. 如果换用同一台服务器上的另一个存档，请填写不同的「存檔代號」，这样每个存档都有自己的建造账本。

两种方式都会自动使用所填密钥对应的默认模型（DeepSeek 使用 `deepseek-flash`，Gemini 使用 `gemini-3.8-flash`，Claude 使用 `claude-sonnet-5-6`）。登录验证只检查模型可用性。
点「資料與日誌」可以打开本次会话的文件夹，里面有 Agent 日志和建造账本。在本机开服时，游戏数据也在这个文件夹里。
