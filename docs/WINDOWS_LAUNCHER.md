# Factorio AI Commander Windows launcher

**English** · [简体中文](WINDOWS_LAUNCHER.zh-CN.md) · [繁體中文](WINDOWS_LAUNCHER.zh-TW.md)

Extract the whole Windows x64 ZIP and double-click `fai-launcher.exe` on a Windows PC with Factorio 2.1 installed.
The launcher and the agent are native programs; nothing else needs to be installed. Recipe solving uses an
installed and licensed COPT 8 when available, and otherwise the bundled HiGHS.

The launcher's interface is in Traditional Chinese. The button names below are given in English with the
original label in brackets.

## Host a server on this PC

1. Choose **Host on this Windows PC and start the agent** (「在此 Windows 開服並啟動 Agent」). Confirm the detected
   `factorio.exe`, or pick the install folder with **Browse** (「瀏覽」).
2. Enter your DeepSeek API key. **Remember key and RCON password** (「記住密鑰與 RCON 密碼」) lets this Windows
   account start directly next time; the key is encrypted with Windows user-scope DPAPI.
3. Optionally choose an existing save ZIP. The first time, the launcher copies it into its data folder and keeps
   using that copy. Leave it empty to create a new map. If the save needs other mods, choose the `mod-list.json`
   in the folder with those mods, and choose whether to enable Space Age to match the save.
4. Press **Start server and agent** (「啟動伺服器與 Agent」). When the window shows it is ready, **Join game**
   (「加入遊戲」) opens your local Factorio with the same mod versions. Other players join with the same Factorio
   and mod versions through **Multiplayer → Connect to address**, using this PC's address and the game UDP port.
5. Type `@ai`, a space and your request in game chat. **Stop** (「停止」) stops the agent and asks the local
   server to save and shut down cleanly.

The launcher enables the bundled AI Bridge mod in its own server folder and makes RCON listen on `127.0.0.1` only.
The game UDP port defaults to `34197` and the RCON port to `27015`; both can be changed in the window.

## Connect to a friend's server

Choose **Connect to an existing server** (「連接已有伺服器」) and enter the host name or IP, the RCON TCP port and
the RCON password. The Factorio host can run on Windows or another platform. It needs Factorio 2.1 with the AI
Bridge mod loaded, and its RCON port must be reachable from the PC running the launcher, for example over a LAN,
a private network or an SSH tunnel.

The server admin copies `mod/factorio_ai_bridge` from the ZIP into the server's mods folder, enables it and
loads the save. In this mode the launcher checks the mod version and starts the agent; **Stop** only stops the
local agent. When you switch to another save on the same host, use a different save code (「存檔代號」) so each
save keeps its own build ledger.

Both modes use DeepSeek's `deepseek-flash`. Signing in only reads the model list. **Data and logs**
(「資料與日誌」) opens the folder with the game, agent logs and the ledger for that session.
