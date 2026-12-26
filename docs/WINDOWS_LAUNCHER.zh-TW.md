# Factorio AI Commander Windows 啟動器

[English](WINDOWS_LAUNCHER.md) · [简体中文](WINDOWS_LAUNCHER.zh-CN.md) · **繁體中文**

完整解壓縮 Windows x64 ZIP，在安裝了 Factorio 2.1 的 Windows 上雙擊 `fai-launcher.exe`。啟動器與 Agent 都是原生程式。配方求解優先使用本機已安裝並授權的 COPT 8；沒有 COPT 或授權不可用時，自動改用內建的 HiGHS，不需另外安裝。

## 在這台 Windows 開服

1. 在「啟動方式」中選擇「在此 Windows 開服並啟動 Agent」。確認「Factorio 程式」中自動偵測到的 `factorio.exe`，或點「瀏覽…」手動選擇。
2. 在「DeepSeek API Key」、「Gemini API Key」或「Claude API Key」中任選一個填入密鑰（三個欄位填哪一個就使用哪一個，其餘兩個留空）。勾選「记住密钥与 RCON 密码（仅限当前 Windows 账号）」會讓此 Windows 帳號下次直接啟動；密鑰使用 Windows 使用者範圍的 DPAPI 加密。
3. 可在「来源存档」選擇現有存檔 ZIP。第一次會在啟動器資料目錄複製一份，後續繼續使用該副本；留空會建立新地圖。若存檔還需要其他模組，可在「其他模组列表」點擊「自动获取」一鍵讀取本機 Factorio 的 `mod-list.json`（或點「浏览…」手動選擇），依遊戲內容設定「启用 Space Age（太空时代）」，並可在右側「游戏语言」下拉選單更改啟動遊戲時使用的語言（預設跟隨系統）。
4. 點「啟動伺服器與 Agent」。視窗顯示就緒後，可點「加入遊戲」開啟相同模組版本的本機 Factorio。其他玩家使用同版本 Factorio 和 Mod，從「多人遊戲 -> 直接連接」輸入這台 Windows 主機的位址及遊戲 UDP 埠即可加入。
5. 在遊戲聊天框輸入 `@ai`、空格和指令。點「停止」會停止 Agent，並請本機伺服器儲存後正常關閉。

啟動器會在自己的伺服器目錄啟用附帶的 AI Bridge 0.2.9，並使本機 RCON 只監聽 `127.0.0.1`。「遊戲 UDP 埠」預設 `34197`，「本機 RCON 埠」預設 `27015`，都可在視窗內更改。

## 連接已有伺服器

1. 在「啟動方式」中選擇「連接已有伺服器，只啟動 Agent」，填入「主機名稱／IP」、「RCON TCP 埠」、「RCON 密碼」，並在「DeepSeek API Key」、「Gemini API Key」或「Claude API Key」中任選一個填入密鑰。
2. Factorio 主機可以在 Windows 或其他平台，需要運行 Factorio 2.1、載入 AI Bridge 0.2.9，且其 RCON 埠能從啟動器所在的 Windows 連到（例如透過區網、私人網路或現有的 SSH 轉送）。管理員可將 ZIP 內的 `mod/factorio_ai_bridge` 放入伺服器模組目錄並啟用，再載入存檔。
3. 點「連接伺服器並啟動 Agent」。啟動器會核對模組版本並啟動 Agent；此模式下點「停止」只會關閉本機 Agent。
4. 換用同一台主機上的另一個存檔時，請填不同的「存檔代號」，讓每個存檔保留各自的建造帳本。

兩種方式都會自動使用所填密鑰對應的預設模型（DeepSeek 為 `deepseek-flash`，Gemini 為 `gemini-3.8-flash`，Claude 為 `claude-sonnet-5-6`），登入驗證只檢查模型可用性。點「資料與日誌」可開啟該次工作階段的 Agent 日誌與建造帳本資料夾（本機開服時遊戲資料也在其中）。
