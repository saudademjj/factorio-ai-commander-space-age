# Factorio AI Commander Windows 啟動器

[English](WINDOWS_LAUNCHER.md) · [简体中文](WINDOWS_LAUNCHER.zh-CN.md) · **繁體中文**

完整解壓縮 Windows x64 ZIP，在安裝了 Factorio 2.1 的 Windows 上雙擊 `fai-launcher.exe`。啟動器與 Agent 直接執行原生程式。配方求解優先使用本機已安裝並授權的 COPT 8；沒有 COPT 或授權不可用時，自動改用內建的 HiGHS，不需另外安裝。

## 在這台 Windows 開服

1. 選擇「在此 Windows 開服並啟動 Agent」，確認自動偵測的 `factorio.exe`，或用「瀏覽」選擇安裝位置。
2. 填入 DeepSeek API Key。勾選「記住密鑰與 RCON 密碼」會讓此 Windows 帳號下次直接啟動。密鑰使用 Windows 使用者範圍的 DPAPI 加密。
3. 可選擇現有存檔 ZIP。第一次會在啟動器資料目錄複製一份，後續繼續使用該副本。存檔留空會建立新地圖。若存檔還需要其他模組，請選擇這些模組同目錄的 `mod-list.json`，並依遊戲內容選擇是否啟用 Space Age。
4. 按「啟動伺服器與 Agent」。視窗顯示就緒後，可按「加入遊戲」開啟相同模組版本的本機 Factorio。其他玩家使用同版本 Factorio 和 Mod，從「多人遊戲 → 直接連接」輸入 Windows 主機位址及遊戲 UDP 埠。
5. 在遊戲聊天輸入 `@ai`、空格和指令。「停止」會停止 Agent，並請本機伺服器儲存後正常關閉。

啟動器在自己的伺服器目錄啟用附帶的 AI Bridge 0.2.7，並使本機 RCON 只監聽 `127.0.0.1`。遊戲 UDP 埠預設 `34197`，RCON 埠預設 `27015`，可在視窗內更改。

## 連接朋友的伺服器

選擇「連接已有伺服器」，填主機名稱或 IP、RCON TCP 埠和 RCON 密碼。Factorio 主機可以在 Windows 或其他平台，需要運行 Factorio 2.1、載入 AI Bridge 0.2.7，且其 RCON 能從啟動器所在的 Windows 連到。可用區網、私人網路或現有的 SSH 轉送。

管理員可將 ZIP 內的 `mod/factorio_ai_bridge` 放入伺服器模組目錄並啟用，再載入存檔。連線模式會核對版本並啟動 Agent，停止時只關閉本機 Agent。換用同一個主機上的另一個存檔時，請填不同的「存檔代號」以保留各自的建造帳本。

兩種方式都使用 DeepSeek 的 `deepseek-flash`。登入驗證只讀取模型清單。「資料與日誌」可開啟該次遊戲、Agent 日誌和獨立帳本所在的資料夾。
