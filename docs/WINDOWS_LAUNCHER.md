# Factorio AI Commander Windows launcher

**English** · [简体中文](WINDOWS_LAUNCHER.zh-CN.md) · [繁體中文](WINDOWS_LAUNCHER.zh-TW.md)

Extract the whole Windows x64 ZIP and double-click `fai-launcher.exe` on a Windows PC with Factorio 2.1 installed.
The launcher and the agent are native programs; nothing else needs to be installed. Recipe solving uses an
installed and licensed COPT 8 when available, and otherwise the bundled HiGHS.

The launcher's interface is in Traditional Chinese. The option, field, and button names below are given in English
with the exact on-screen label in brackets.

## Host a server on this PC

1. Under **Startup mode** (「啟動方式」), choose **Host on this Windows PC and start the agent**
   (「在此 Windows 開服並啟動 Agent」). Confirm the auto-detected `factorio.exe` in **Factorio binary**
   (「Factorio 程式」), or pick it with **Browse** (「瀏覽…」).
2. Enter your key in one of **DeepSeek API Key**, **Gemini API Key**, or **Claude API Key** (whichever field you
   fill in is the provider the launcher uses; leave the other two empty). Checking **Remember key and RCON password**
   (「记住密钥与 RCON 密码（仅限当前 Windows 账号）」) lets this Windows account start
   directly next time; keys are encrypted with Windows user-scope DPAPI.
3. Optionally choose an existing save ZIP in **Source save** (「来源存档」). The first time, the launcher copies it
   into its data folder and keeps using that copy. Leave it empty to create a new map. If the save needs other mods,
   click **Auto-detect** (「自动获取」) to pick up your Factorio `mod-list.json` automatically or choose it with
   **Browse** (「浏览…」) in **Other mod list** (「其他模组列表」), set **Enable Space Age**
   (「启用 Space Age（太空时代）」) to match the save, and optionally pick the client language in **Game language**
   (「游戏语言」, defaults to system language).
4. Press **Start server and agent** (「啟動伺服器與 Agent」). When the window shows it is ready, **Join game**
   (「加入遊戲」) opens your local Factorio with the same mod versions. Other players join with the same Factorio
   and mod versions through **Multiplayer -> Connect to address**, using this PC's address and the game UDP port.
5. Type `@ai`, a space, and your request in game chat. **Stop** (「停止」) stops the agent and asks the local
   server to save and shut down cleanly.

The launcher enables the bundled AI Bridge 0.2.9 mod in its own server folder and makes RCON listen on `127.0.0.1`
only. **Game UDP port** (「遊戲 UDP 埠」) defaults to `34197` and **Local RCON port** (「本機 RCON 埠」) defaults
to `27015`; both can be changed in the window.

## Connect to a friend's server

1. Under **Startup mode** (「啟動方式」), choose **Connect to an existing server, start agent only**
   (「連接已有伺服器，只啟動 Agent」), enter **Host name / IP** (「主機名稱／IP」), **RCON TCP port**
   (「RCON TCP 埠」), **RCON password** (「RCON 密碼」), and fill in one of **DeepSeek API Key**, **Gemini API Key**,
   or **Claude API Key**.
2. The Factorio host can run on Windows or another platform. It needs Factorio 2.1 with AI Bridge 0.2.9 loaded, and
   its RCON port must be reachable from the PC running the launcher, for example over a LAN, a private network, or
   an SSH tunnel. The server admin copies `mod/factorio_ai_bridge` from the ZIP into the server's mods folder,
   enables it, and loads the save.
3. Press **Connect to server and start agent** (「連接伺服器並啟動 Agent」). The launcher checks the mod version
   and starts the agent. In this mode **Stop** (「停止」) only stops the local agent.
4. When you switch to another save on the same host, use a different **Save code** (「存檔代號」) so each save
   keeps its own build ledger.

Both modes use the default model for the provider whose API key is filled in (`deepseek-flash` for DeepSeek,
`gemini-3.8-flash` for Gemini, or `claude-sonnet-5-6` for Claude). Signing in only checks model availability.
**Data and logs** (「資料與日誌」) opens the folder with agent logs and the build ledger for that session (and the
game data when hosting locally).
