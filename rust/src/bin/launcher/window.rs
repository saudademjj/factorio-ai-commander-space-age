use super::{
    engine::{Event, Request, Worker},
    game::JoinGame,
    profile::{
        app_home, build_mode_index, build_mode_label, bundled_mod, detect_game_mod_list,
        factorio_root_from_input, game_locale_index, game_locale_label, password, port,
        remote_host, ApiKeys, Mode, Preferences, BUILD_MODES, GAME_LOCALES,
    },
};
use fai::core::{Error, Result};
use std::{
    cell::RefCell,
    io,
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    ptr::null,
    sync::mpsc::TryRecvError,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
        CreateFontW, DeleteObject, GetMonitorInfoW, GetSysColorBrush, MonitorFromRect, SetBkMode,
        COLOR_WINDOW, HFONT, MONITORINFO, MONITOR_DEFAULTTONEAREST, TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::{
            Dialogs::{
                GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
                OFN_PATHMUSTEXIST, OPENFILENAMEW,
            },
            EM_LIMITTEXT,
        },
        HiDpi::{
            AdjustWindowRectExForDpi, GetDpiForWindow, SetProcessDpiAwarenessContext,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        Input::KeyboardAndMouse::EnableWindow,
        Shell::ShellExecuteW,
        WindowsAndMessaging::*,
    },
};

const TITLE: &str = "异星工厂 AI 指挥官（Factorio AI Commander）";
const WIDTH: i32 = 696;
const HEIGHT: i32 = 664;
const WINDOW_STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
const TIMER: usize = 1;

const MODE: u16 = 100;
const BUILD_MODE: u16 = 103;
const KEY_DEEPSEEK: u16 = 101;
const KEY_GEMINI: u16 = 104;
const KEY_CLAUDE: u16 = 105;
const REMEMBER: u16 = 102;
const FACTORIO: u16 = 110;
const SAVE: u16 = 111;
const MOD_LIST: u16 = 112;
const GAME_PORT: u16 = 113;
const LOCAL_PORT: u16 = 114;
const SPACE_AGE: u16 = 115;
const BROWSE_FACTORIO: u16 = 116;
const BROWSE_SAVE: u16 = 117;
const BROWSE_MODS: u16 = 118;
const DETECT_MODS: u16 = 119;
const GAME_LOCALE: u16 = 124;
const REMOTE_HOST: u16 = 120;
const REMOTE_PORT: u16 = 121;
const REMOTE_PASSWORD: u16 = 122;
const REMOTE_SAVE: u16 = 123;
const START: u16 = 130;
const STOP: u16 = 131;
const JOIN: u16 = 132;
const LOGS: u16 = 133;
const STATUS: u16 = 134;

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn win_error(action: &str) -> Error {
    Error::Io(format!("{action}：{}", io::Error::last_os_error()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Common,
    Local,
    Remote,
}

struct Control {
    id: u16,
    handle: HWND,
    rect: [i32; 4],
    group: Group,
    font: usize,
    editable: bool,
}

struct Window {
    hwnd: HWND,
    home: PathBuf,
    bundle: PathBuf,
    preferences: Preferences,
    controls: Vec<Control>,
    fonts: [HFONT; 2],
    worker: Option<Worker>,
    join: Option<JoinGame>,
    data_folder: PathBuf,
    close_after_stop: bool,
}

pub(super) fn run() -> Result<()> {
    let home = app_home()?;
    let bundle = bundled_mod()?;
    let (preferences, message) = match Preferences::load(&home) {
        Ok(prefs) => (
            prefs,
            "填写任意一个 API Key（DeepSeek / Gemini / Claude）并选择建造模式后即可启动（填哪个用哪个）。"
                .into(),
        ),
        Err(error) => (Preferences::default(), error.to_string()),
    };
    let class = wide("FactorioAICommanderLauncher");
    let title = wide(TITLE);
    let hwnd = unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let handle = GetModuleHandleW(null());
        let registry = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: handle,
            hCursor: LoadCursorW(0, IDC_ARROW),
            hIcon: LoadIconW(0, IDI_APPLICATION),
            hbrBackground: (COLOR_WINDOW + 1) as isize,
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        if RegisterClassW(&registry) == 0 {
            return Err(win_error("无法注册启动器窗口"));
        }
        // `build` sets the size, once the monitor is known.
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WINDOW_STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            handle,
            null(),
        )
    };
    if hwnd == 0 {
        return Err(win_error("无法创建启动器窗口"));
    }
    let mut window = Window {
        hwnd,
        home: home.clone(),
        bundle,
        preferences,
        controls: Vec::new(),
        fonts: [0; 2],
        worker: None,
        join: None,
        data_folder: home,
        close_after_stop: false,
    };
    window.build(&message)?;
    WINDOW.with(|cell| *cell.borrow_mut() = Some(window));
    unsafe {
        SetTimer(hwnd, TIMER, 150, None);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        let mut event: MSG = zeroed();
        loop {
            match GetMessageW(&mut event, 0, 0, 0) {
                -1 => return Err(win_error("无法读取窗口消息")),
                0 => break,
                _ => {
                    if IsDialogMessageW(hwnd, &event) == 0 {
                        TranslateMessage(&event);
                        DispatchMessageW(&event);
                    }
                }
            }
        }
    }
    WINDOW.with(|cell| cell.borrow_mut().take());
    Ok(())
}

pub(super) fn report_error(message: &str) {
    dialog(0, message, MB_OK | MB_ICONERROR);
}

fn dialog(hwnd: HWND, message: &str, flags: u32) -> i32 {
    let text = wide(message);
    let title = wide(TITLE);
    unsafe { MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), flags) }
}

fn scale(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

/// The window cannot be resized or scrolled, so on a small or highly scaled screen the layout uses
/// a lower DPI than the monitor's, the highest at which `WIDTH` x `HEIGHT` fits in `room`.
fn layout_dpi(dpi: u32, room: (i32, i32)) -> u32 {
    let fit = (room.0 * 96 / WIDTH).min(room.1 * 96 / HEIGHT);
    dpi.min(fit.max(48) as u32)
}

impl Window {
    fn build(&mut self, initial: &str) -> Result<()> {
        let group = Group::Common;
        self.control(0, "STATIC", TITLE, 0, 0, [24, 18, 652, 40], group, 1)?;
        self.label("启动方式", 70, group)?;
        self.control(
            MODE,
            "COMBOBOX",
            "",
            CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
            0,
            [162, 66, 510, 170],
            group,
            0,
        )?;
        for text in [
            "在这台 Windows 开服并启动 Agent",
            "连接已有服务器，只启动 Agent",
        ] {
            let text = wide(text);
            unsafe {
                SendMessageW(self.handle(MODE), CB_ADDSTRING, 0, text.as_ptr() as LPARAM);
            }
        }
        self.label("建造模式", 112, group)?;
        self.control(
            BUILD_MODE,
            "COMBOBOX",
            "",
            CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
            0,
            [162, 108, 510, 210],
            group,
            0,
        )?;
        for (_, text) in BUILD_MODES {
            let text = wide(text);
            unsafe {
                SendMessageW(
                    self.handle(BUILD_MODE),
                    CB_ADDSTRING,
                    0,
                    text.as_ptr() as LPARAM,
                );
            }
        }
        self.label("DeepSeek API Key", 154, group)?;
        self.edit(KEY_DEEPSEEK, 162, 148, 510, ES_PASSWORD as u32, group)?;
        self.label("Gemini API Key", 194, group)?;
        self.edit(KEY_GEMINI, 162, 188, 510, ES_PASSWORD as u32, group)?;
        self.label("Claude API Key", 234, group)?;
        self.edit(KEY_CLAUDE, 162, 228, 510, ES_PASSWORD as u32, group)?;
        self.control(
            REMEMBER,
            "BUTTON",
            "记住密钥与 RCON 密码（仅限当前 Windows 账号）",
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            0,
            [162, 269, 510, 30],
            group,
            0,
        )?;

        let group = Group::Local;
        self.control(0, "STATIC", "本机开服", 0, 0, [24, 311, 120, 28], group, 0)?;
        self.path(FACTORIO, BROWSE_FACTORIO, "Factorio 主程序", 344)?;
        self.path(SAVE, BROWSE_SAVE, "来源存档", 386)?;
        self.label("其他模组列表", 434, group)?;
        self.edit(MOD_LIST, 162, 428, 336, 0, group)?;
        self.control(
            DETECT_MODS,
            "BUTTON",
            "自动获取",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            [506, 428, 85, 31],
            group,
            0,
        )?;
        self.control(
            BROWSE_MODS,
            "BUTTON",
            "浏览…",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            [599, 428, 73, 31],
            group,
            0,
        )?;
        self.label("游戏 UDP 端口", 476, group)?;
        self.edit(GAME_PORT, 162, 469, 130, ES_NUMBER as u32, group)?;
        self.control(
            0,
            "STATIC",
            "本机 RCON 端口",
            0,
            0,
            [327, 476, 136, 30],
            group,
            0,
        )?;
        self.edit(LOCAL_PORT, 462, 469, 130, ES_NUMBER as u32, group)?;
        self.control(
            SPACE_AGE,
            "BUTTON",
            "启用 Space Age（太空时代）",
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            0,
            [162, 509, 218, 29],
            group,
            0,
        )?;
        self.control(
            0,
            "STATIC",
            "游戏语言",
            0,
            0,
            [388, 513, 72, 26],
            group,
            0,
        )?;
        self.control(
            GAME_LOCALE,
            "COMBOBOX",
            "",
            CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
            0,
            [462, 507, 210, 240],
            group,
            0,
        )?;
        for (_, text) in GAME_LOCALES {
            let text = wide(text);
            unsafe {
                SendMessageW(
                    self.handle(GAME_LOCALE),
                    CB_ADDSTRING,
                    0,
                    text.as_ptr() as LPARAM,
                );
            }
        }
        self.control(
            0,
            "STATIC",
            "存档留空会创建新地图；运行中也可直接切换上方建造模式或在游戏内输入 /fai-mode。",
            0,
            0,
            [162, 540, 510, 26],
            group,
            0,
        )?;

        let group = Group::Remote;
        self.control(
            0,
            "STATIC",
            "已有服务器",
            0,
            0,
            [24, 311, 128, 28],
            group,
            0,
        )?;
        for (id, label, y, styles) in [
            (REMOTE_HOST, "主机名 / IP", 344, 0),
            (REMOTE_PORT, "RCON TCP 端口", 386, ES_NUMBER as u32),
            (REMOTE_PASSWORD, "RCON 密码", 428, ES_PASSWORD as u32),
            (REMOTE_SAVE, "存档代号", 470, 0),
        ] {
            self.label(label, y + 6, group)?;
            self.edit(id, 162, y, 510, styles, group)?;
        }
        self.control(
            0,
            "STATIC",
            "服务器需加载 AI Bridge 0.2.9；换存档时请填写新代号。运行中也可直接切换上方建造模式。",
            0,
            0,
            [162, 520, 510, 42],
            group,
            0,
        )?;

        let group = Group::Common;
        for (id, label, x, width) in [
            (START, "启动", 24, 210),
            (STOP, "停止", 246, 112),
            (JOIN, "加入游戏", 370, 126),
            (LOGS, "数据与日志", 508, 164),
        ] {
            let style = if id == START {
                BS_DEFPUSHBUTTON
            } else {
                BS_PUSHBUTTON
            };
            self.control(
                id,
                "BUTTON",
                label,
                style as u32 | WS_TABSTOP,
                0,
                [x, 574, width, 39],
                group,
                0,
            )?;
        }
        self.control(
            STATUS,
            "STATIC",
            initial,
            0,
            0,
            [24, 620, 648, 38],
            group,
            0,
        )?;
        unsafe {
            SendMessageW(
                self.handle(MODE),
                CB_SETCURSEL,
                usize::from(self.preferences.mode == Mode::Remote),
                0,
            );
            SendMessageW(
                self.handle(BUILD_MODE),
                CB_SETCURSEL,
                build_mode_index(&self.preferences.build_mode),
                0,
            );
            SendMessageW(
                self.handle(GAME_LOCALE),
                CB_SETCURSEL,
                game_locale_index(&self.preferences.game_locale),
                0,
            );
            for id in [KEY_DEEPSEEK, KEY_GEMINI, KEY_CLAUDE, REMOTE_PASSWORD] {
                SendMessageW(self.handle(id), EM_LIMITTEXT, 512, 0);
            }
            for id in [GAME_PORT, LOCAL_PORT, REMOTE_PORT] {
                SendMessageW(self.handle(id), EM_LIMITTEXT, 5, 0);
            }
        }
        for (id, value) in [
            (FACTORIO, self.preferences.factorio.clone()),
            (SAVE, self.preferences.save.clone()),
            (MOD_LIST, self.preferences.mod_list.clone()),
            (GAME_PORT, self.preferences.game_port.to_string()),
            (LOCAL_PORT, self.preferences.local_rcon_port.to_string()),
            (REMOTE_HOST, self.preferences.remote_host.clone()),
            (REMOTE_PORT, self.preferences.remote_port.to_string()),
            (REMOTE_SAVE, self.preferences.remote_save.clone()),
        ] {
            self.set_text(id, &value);
        }
        self.set_check(REMEMBER, self.preferences.remember);
        self.set_check(SPACE_AGE, self.preferences.space_age);
        match self.preferences.credentials() {
            Ok((keys, rcon)) => {
                self.set_text(KEY_DEEPSEEK, &keys.deepseek);
                self.set_text(KEY_GEMINI, &keys.gemini);
                self.set_text(KEY_CLAUDE, &keys.claude);
                self.set_text(REMOTE_PASSWORD, &rcon);
                if keys.any_non_empty() {
                    self.status("配置已加载，可直接点击启动。");
                }
            }
            Err(error) => self.status(&error.to_string()),
        }
        unsafe {
            let mut area: RECT = zeroed();
            GetWindowRect(self.hwnd, &mut area);
            self.place(GetDpiForWindow(self.hwnd).max(96), area, true);
        }
        self.set_mode();
        self.buttons(false);
        Ok(())
    }

    fn control(
        &mut self,
        id: u16,
        class: &str,
        text: &str,
        style: u32,
        ex: u32,
        rect: [i32; 4],
        group: Group,
        font: usize,
    ) -> Result<()> {
        let class = wide(class);
        let text = wide(text);
        let [x, y, w, h] = rect;
        let handle = unsafe {
            CreateWindowExW(
                ex,
                class.as_ptr(),
                text.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                self.hwnd,
                id as isize,
                GetModuleHandleW(null()),
                null(),
            )
        };
        if handle == 0 {
            return Err(win_error("无法创建窗口控件"));
        }
        self.controls.push(Control {
            id,
            handle,
            rect,
            group,
            font,
            editable: style & WS_TABSTOP != 0
                && !matches!(id, START | STOP | JOIN | LOGS | BUILD_MODE | GAME_LOCALE),
        });
        Ok(())
    }

    fn label(&mut self, text: &str, y: i32, group: Group) -> Result<()> {
        self.control(0, "STATIC", text, 0, 0, [24, y, 136, 30], group, 0)
    }

    fn edit(
        &mut self,
        id: u16,
        x: i32,
        y: i32,
        width: i32,
        style: u32,
        group: Group,
    ) -> Result<()> {
        self.control(
            id,
            "EDIT",
            "",
            WS_TABSTOP | ES_AUTOHSCROLL as u32 | style,
            WS_EX_CLIENTEDGE,
            [x, y, width, 31],
            group,
            0,
        )
    }

    fn path(&mut self, field: u16, browse: u16, label: &str, y: i32) -> Result<()> {
        self.label(label, y + 6, Group::Local)?;
        self.edit(field, 162, y, 427, 0, Group::Local)?;
        self.control(
            browse,
            "BUTTON",
            "浏览…",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            [599, y, 73, 31],
            Group::Local,
            0,
        )
    }

    /// Sizes the window for the monitor that `area` is on and keeps its top left corner, unless
    /// `inside` is set and it would stick out of the work area.
    unsafe fn place(&mut self, dpi: u32, area: RECT, inside: bool) {
        let mut frame: RECT = zeroed();
        AdjustWindowRectExForDpi(&mut frame, WINDOW_STYLE, 0, 0, dpi);
        let (frame_width, frame_height) = (frame.right - frame.left, frame.bottom - frame.top);
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..zeroed()
        };
        let known = GetMonitorInfoW(MonitorFromRect(&area, MONITOR_DEFAULTTONEAREST), &mut monitor) != 0;
        let work = monitor.rcWork;
        let layout = if known {
            let room = (
                work.right - work.left - frame_width,
                work.bottom - work.top - frame_height,
            );
            layout_dpi(dpi, room)
        } else {
            dpi
        };
        let width = scale(WIDTH, layout) + frame_width;
        let height = scale(HEIGHT, layout) + frame_height;
        let (mut left, mut top) = (area.left, area.top);
        if known && inside {
            left = left.min(work.right - width).max(work.left);
            top = top.min(work.bottom - height).max(work.top);
        }
        SetWindowPos(self.hwnd, 0, left, top, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
        self.position(layout);
    }

    fn position(&mut self, dpi: u32) {
        let face = wide("Microsoft YaHei UI");
        let fonts = [(-16, 400), (-26, 600)].map(|(height, weight)| unsafe {
            CreateFontW(
                -scale(-height, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                face.as_ptr(),
            )
        });
        for control in &self.controls {
            let [x, y, w, h] = control.rect.map(|n| scale(n, dpi));
            unsafe {
                MoveWindow(control.handle, x, y, w, h, 1);
                if fonts[control.font] != 0 {
                    SendMessageW(control.handle, WM_SETFONT, fonts[control.font] as WPARAM, 1);
                }
            }
        }
        for font in self.fonts {
            if font != 0 {
                unsafe {
                    DeleteObject(font);
                }
            }
        }
        self.fonts = fonts;
    }

    fn handle(&self, id: u16) -> HWND {
        self.controls
            .iter()
            .find(|control| control.id == id)
            .expect("known widget")
            .handle
    }

    fn set_text(&self, id: u16, value: &str) {
        let text = wide(value);
        unsafe {
            SetWindowTextW(self.handle(id), text.as_ptr());
        }
    }

    fn text(&self, id: u16) -> String {
        let handle = self.handle(id);
        unsafe {
            let len = GetWindowTextLengthW(handle).max(0);
            let mut buffer = vec![0; len as usize + 1];
            let read = GetWindowTextW(handle, buffer.as_mut_ptr(), len + 1).max(0);
            String::from_utf16_lossy(&buffer[..read as usize])
        }
    }

    fn set_check(&self, id: u16, checked: bool) {
        unsafe {
            SendMessageW(self.handle(id), BM_SETCHECK, usize::from(checked), 0);
        }
    }

    fn checked(&self, id: u16) -> bool {
        unsafe { SendMessageW(self.handle(id), BM_GETCHECK, 0, 0) == 1 }
    }

    fn mode(&self) -> Mode {
        if unsafe { SendMessageW(self.handle(MODE), CB_GETCURSEL, 0, 0) } == 1 {
            Mode::Remote
        } else {
            Mode::Local
        }
    }

    fn build_mode(&self) -> &'static str {
        let index = unsafe { SendMessageW(self.handle(BUILD_MODE), CB_GETCURSEL, 0, 0) };
        BUILD_MODES
            .get(usize::try_from(index).unwrap_or(0))
            .map_or("ghost", |(id, _)| *id)
    }

    fn on_build_mode_changed(&mut self) {
        let mode = self.build_mode();
        self.preferences.build_mode = mode.into();
        if let Some(worker) = &self.worker {
            worker.set_build_mode(mode.into());
            self.status(&format!("正在切换建造模式为：{}…", build_mode_label(mode)));
        } else {
            self.status(&format!("已选择建造模式：{}", build_mode_label(mode)));
        }
    }

    fn game_locale(&self) -> &'static str {
        let index = unsafe { SendMessageW(self.handle(GAME_LOCALE), CB_GETCURSEL, 0, 0) };
        GAME_LOCALES
            .get(usize::try_from(index).unwrap_or(0))
            .map_or("auto", |(code, _)| *code)
    }

    fn on_game_locale_changed(&mut self) {
        let locale = self.game_locale();
        let save_err = self.preferences.save_game_locale(&self.home, locale).err();
        if let Some(join) = &mut self.join {
            join.locale = locale.into();
        }
        if let Some(err) = save_err {
            self.status(&format!(
                "已选择游戏语言：{}（保存配置失败：{err}）",
                game_locale_label(locale)
            ));
        } else if self.join.is_some() {
            self.status(&format!(
                "已选择游戏语言：{}（点击“加入游戏”时生效）",
                game_locale_label(locale)
            ));
        } else {
            self.status(&format!("已选择游戏语言：{}", game_locale_label(locale)));
        }
    }

    fn detect_mods(&mut self) -> Result<()> {
        let factorio = self.text(FACTORIO);
        let found = detect_game_mod_list(&factorio)?;
        self.set_text(MOD_LIST, &found.path.to_string_lossy());
        let mut unavailable_space_age = false;
        if let Some(enabled) = found.space_age_enabled {
            let has_space_age = factorio_root_from_input(&factorio)
                .is_some_and(|root| root.join("data").join("space-age").is_dir());
            if enabled && !has_space_age {
                self.set_check(SPACE_AGE, false);
                unavailable_space_age = true;
            } else {
                self.set_check(SPACE_AGE, enabled);
            }
        }
        let space_age_note = if unavailable_space_age {
            "（该列表启用了 Space Age，但当前游戏目录未安装此 DLC，已取消勾选）"
        } else {
            ""
        };
        if !found.missing_mods.is_empty() {
            let missing = found.missing_mods.join("、");
            self.status(&format!(
                "已获取 mod-list.json，但缺少以下已启用 Mod 文件：{missing}。{space_age_note}"
            ));
        } else if found.enabled_mods.is_empty() {
            self.status(&format!(
                "已获取游戏 mod-list.json（当前未启用第三方 Mod，仅加载官方内容与 AI Bridge）。{space_age_note}"
            ));
        } else {
            let preview: Vec<&str> = found
                .enabled_mods
                .iter()
                .take(3)
                .map(String::as_str)
                .collect();
            let suffix = if found.enabled_mods.len() > 3 {
                " 等"
            } else {
                ""
            };
            self.status(&format!(
                "已自动获取游戏 Mod 列表（{} 个已启用第三方 Mod：{}{}）。{space_age_note}",
                found.enabled_mods.len(),
                preview.join("、"),
                suffix
            ));
        }
        Ok(())
    }

    fn set_mode(&self) {
        let remote = self.mode() == Mode::Remote;
        for control in &self.controls {
            let visible = match control.group {
                Group::Common => true,
                Group::Local => !remote,
                Group::Remote => remote,
            };
            unsafe {
                ShowWindow(control.handle, if visible { SW_SHOW } else { SW_HIDE });
            }
        }
        self.set_text(
            START,
            if remote {
                "连接服务器并启动 Agent"
            } else {
                "启动服务器与 Agent"
            },
        );
    }

    fn buttons(&self, busy: bool) {
        unsafe {
            EnableWindow(self.handle(START), i32::from(!busy));
            EnableWindow(self.handle(STOP), i32::from(busy));
            EnableWindow(self.handle(JOIN), i32::from(self.join.is_some()));
            for control in self.controls.iter().filter(|control| control.editable) {
                EnableWindow(control.handle, i32::from(!busy));
            }
        }
    }

    fn status(&self, value: &str) {
        self.set_text(STATUS, value);
    }

    fn start(&mut self) -> Result<()> {
        if self.worker.is_some() {
            return Ok(());
        }
        let mut prefs = self.preferences.clone();
        prefs.mode = self.mode();
        prefs.build_mode = self.build_mode().into();
        prefs.remember = self.checked(REMEMBER);
        let keys = ApiKeys {
            deepseek: self.text(KEY_DEEPSEEK).trim().to_owned(),
            gemini: self.text(KEY_GEMINI).trim().to_owned(),
            claude: self.text(KEY_CLAUDE).trim().to_owned(),
        };
        keys.select()?;
        let rcon_password = self.text(REMOTE_PASSWORD);
        match prefs.mode {
            Mode::Local => {
                prefs.factorio = self.text(FACTORIO);
                prefs.save = self.text(SAVE);
                prefs.mod_list = self.text(MOD_LIST);
                prefs.game_port = port(&self.text(GAME_PORT), "游戏 UDP 端口")?;
                prefs.local_rcon_port = port(&self.text(LOCAL_PORT), "本机 RCON 端口")?;
                prefs.space_age = self.checked(SPACE_AGE);
                prefs.game_locale = self.game_locale().into();
            }
            Mode::Remote => {
                prefs.remote_host = remote_host(&self.text(REMOTE_HOST))?;
                prefs.remote_port = port(&self.text(REMOTE_PORT), "RCON TCP 端口")?;
                password(&rcon_password, "RCON 密码")?;
                prefs.remote_save = self.text(REMOTE_SAVE).trim().to_owned();
                if prefs.remote_save.is_empty() {
                    prefs.remote_save = "default".into();
                }
                if prefs.remote_save.len() > 120 {
                    return Err(Error::Value("存档代号太长".into()));
                }
            }
        }
        let worker = Worker::launch(Request {
            preferences: prefs.clone(),
            home: self.home.clone(),
            bundle: self.bundle.clone(),
            keys,
            remote_password: rcon_password,
        })?;
        self.preferences = prefs;
        self.worker = Some(worker);
        self.data_folder = self.home.clone();
        self.join = None;
        self.buttons(true);
        self.status("准备启动…");
        Ok(())
    }

    fn stop(&self) {
        if let Some(worker) = &self.worker {
            worker.stop();
            unsafe {
                EnableWindow(self.handle(STOP), 0);
            }
            self.status("正在停止…");
        }
    }

    fn poll(&mut self) -> bool {
        let mut messages = Vec::new();
        if let Some(worker) = &self.worker {
            loop {
                match worker.events.try_recv() {
                    Ok(event) => {
                        let finished = matches!(event, Event::Finished { .. });
                        messages.push(event);
                        if finished {
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        messages.push(Event::Finished {
                            message: "启动线程已意外结束。".into(),
                            failed: true,
                        });
                        break;
                    }
                }
            }
        }
        for message in messages {
            match message {
                Event::Progress(text) => self.status(&text),
                Event::Folder(folder) => self.data_folder = folder,
                Event::Running { message, join } => {
                    self.join = join;
                    if self.worker.as_ref().is_some_and(|worker| {
                        !worker.cancel.load(std::sync::atomic::Ordering::Acquire)
                    }) {
                        self.buttons(true);
                        self.status(&message);
                    }
                }
                Event::ServerOnly(detail) => {
                    self.close_after_stop = false;
                    self.buttons(true);
                    self.status(&detail);
                }
                Event::Finished { message, failed } => {
                    self.worker = None;
                    self.join = None;
                    self.buttons(false);
                    self.status(&message);
                    if self.close_after_stop {
                        return true;
                    }
                    if failed {
                        dialog(self.hwnd, &message, MB_OK | MB_ICONERROR);
                    }
                }
            }
        }
        false
    }

    fn close(&mut self) -> bool {
        if self.worker.is_none() {
            return true;
        }
        if !self.close_after_stop
            && dialog(
                self.hwnd,
                "要停止 Agent 和由本窗口启动的本机服务器，再关闭窗口吗？",
                MB_OKCANCEL | MB_ICONQUESTION,
            ) == IDOK
        {
            self.close_after_stop = true;
            self.stop();
        }
        false
    }

    fn click(&mut self, id: u16) -> Result<()> {
        match id {
            START => self.start()?,
            STOP => self.stop(),
            JOIN => {
                let locale = self.game_locale().into();
                if let Some(game) = &mut self.join {
                    game.locale = locale;
                    game.open()?;
                }
            }
            LOGS => {
                std::fs::create_dir_all(&self.data_folder)?;
                open_folder(self.hwnd, &self.data_folder)?;
            }
            DETECT_MODS => self.detect_mods()?,
            BROWSE_FACTORIO | BROWSE_SAVE | BROWSE_MODS => {
                let (field, caption, filter) = match id {
                    BROWSE_FACTORIO => (
                        FACTORIO,
                        "选择 Factorio 主程序",
                        "Factorio (*.exe)\0*.exe\0",
                    ),
                    BROWSE_SAVE => (SAVE, "选择来源存档", "Factorio 存档 (*.zip)\0*.zip\0"),
                    _ => (
                        MOD_LIST,
                        "选择其他模组列表",
                        "Factorio 模组列表 (mod-list.json)\0mod-list.json\0",
                    ),
                };
                if let Some(path) = pick_file(self.hwnd, caption, filter) {
                    self.set_text(field, &path);
                }
            }
            _ => (),
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        for font in self.fonts {
            if font != 0 {
                unsafe {
                    DeleteObject(font);
                }
            }
        }
    }
}

fn open_folder(hwnd: HWND, path: &Path) -> Result<()> {
    let action = wide("open");
    let directory = wide(&path.to_string_lossy());
    let status = unsafe {
        ShellExecuteW(
            hwnd,
            action.as_ptr(),
            directory.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if status > 32 {
        Ok(())
    } else {
        Err(Error::Io("无法打开文件夹".into()))
    }
}

fn pick_file(hwnd: HWND, title: &str, filter: &str) -> Option<String> {
    let title = wide(title);
    let filter = wide(filter);
    let mut filename = vec![0u16; 32768];
    let mut data: OPENFILENAMEW = unsafe { zeroed() };
    data.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    data.hwndOwner = hwnd;
    data.lpstrTitle = title.as_ptr();
    data.lpstrFilter = filter.as_ptr();
    data.lpstrFile = filename.as_mut_ptr();
    data.nMaxFile = filename.len() as u32;
    data.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut data) } == 0 {
        return None;
    }
    let size = filename
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(filename.len());
    Some(String::from_utf16_lossy(&filename[..size]))
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CTLCOLORSTATIC {
        SetBkMode(wp as isize, TRANSPARENT as i32);
        return GetSysColorBrush(COLOR_WINDOW);
    }
    if msg == WM_DESTROY {
        KillTimer(hwnd, TIMER);
        PostQuitMessage(0);
        return 0;
    }
    let mut handled = false;
    let mut destroy = false;
    if matches!(msg, WM_COMMAND | WM_TIMER | WM_CLOSE | WM_DPICHANGED) {
        WINDOW.with(|cell| {
            let Ok(mut current) = cell.try_borrow_mut() else {
                return;
            };
            let Some(window) = current.as_mut() else {
                return;
            };
            match msg {
                WM_COMMAND => {
                    let id = wp as u16;
                    let code = (wp >> 16) as u16;
                    if id == MODE && code == CBN_SELCHANGE as u16 {
                        window.set_mode();
                    } else if id == BUILD_MODE && code == CBN_SELCHANGE as u16 {
                        window.on_build_mode_changed();
                    } else if id == GAME_LOCALE && code == CBN_SELCHANGE as u16 {
                        window.on_game_locale_changed();
                    } else if code == BN_CLICKED as u16 {
                        if let Err(error) = window.click(id) {
                            let message = error.to_string();
                            window.status(&message);
                            dialog(hwnd, &message, MB_OK | MB_ICONERROR);
                        }
                    }
                }
                WM_TIMER => destroy = window.poll(),
                WM_CLOSE => destroy = window.close(),
                WM_DPICHANGED => {
                    // Moving it here could push it back to the other monitor during a drag.
                    window.place(u32::from(wp as u16), *(lp as *const RECT), false);
                }
                _ => unreachable!(),
            }
            handled = true;
        });
    }
    if destroy {
        DestroyWindow(hwnd);
    }
    if handled {
        0
    } else {
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_shrinks_only_when_the_window_would_not_fit() {
        // Room left by a 48 px taskbar and a 31 px title bar, both scaled.
        let room = |width: i32, height: i32, dpi: u32| (width - scale(16, dpi), height - scale(48 + 31, dpi));
        for (width, height, dpi) in [(1366, 768, 96), (1920, 1080, 120), (2560, 1440, 144)] {
            assert_eq!(layout_dpi(dpi, room(width, height, dpi)), dpi, "{width}x{height} at {dpi} dpi");
        }
        for (width, height, dpi) in [(1920, 1080, 144), (1920, 1080, 168), (1280, 720, 96), (600, 1080, 96)] {
            let room = room(width, height, dpi);
            let layout = layout_dpi(dpi, room);
            assert!(layout < dpi, "{width}x{height} at {dpi} dpi");
            assert!(scale(WIDTH, layout) <= room.0 && scale(HEIGHT, layout) <= room.1);
            assert!(
                scale(WIDTH, layout + 1) >= room.0 || scale(HEIGHT, layout + 1) >= room.1,
                "smaller than needed"
            );
        }
    }
}
