mod profile;
mod select;
mod settings;

use ansi_to_tui::IntoText;
use anyhow::{bail, Context};
use console::measure_text_width;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use profile::Profile彈窗;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};
use ratatui::{Frame, Terminal};
use rime_plum::{
    下載參數, 下載進度, 下載進度回調, 場地配置檔, 工作區配置, 工作場地, 處方執行選項
};
use settings::{下載設定, 終端配置};
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;
use structopt::StructOpt;
use vt100::Parser;

enum 執行事件 {
    輸出(String),
    進度(Option<String>),
    結束(anyhow::Result<()>),
}

struct Tui日誌器;

static TUI日誌發送端: std::sync::Mutex<Option<mpsc::Sender<執行事件>>> =
    std::sync::Mutex::new(None);
static TUI日誌級別: AtomicU8 = AtomicU8::new(3);
static TUI日誌器: Tui日誌器 = Tui日誌器;

impl log::Log for Tui日誌器 {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        let 級別 = match metadata.level() {
            log::Level::Error => 1,
            log::Level::Warn => 2,
            log::Level::Info => 3,
            log::Level::Debug => 4,
            log::Level::Trace => 5,
        };
        級別 <= TUI日誌級別.load(Ordering::Relaxed)
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if let Ok(sender) = TUI日誌發送端.lock() {
            if let Some(sender) = sender.as_ref() {
                let _ = sender.send(執行事件::輸出(format!("{}\n", record.args())));
            }
        }
    }

    fn flush(&self) {}
}

/// 命令執行期間把標準錯誤重定向至臨時文件.
///
/// `librime` 等 C/C++ 庫繞過 Rust 的 `log` 宏直接寫入 stderr, 若放任其輸出到
/// 終端便會覆蓋備用屏幕上的 TUI 畫面. 捕獲到的內容在命令結束後再送回日誌面板,
/// 既不丟失診斷信息, 也不破壞界面.
struct 標準錯誤捕獲 {
    原始描述符: std::os::raw::c_int,
    暫存檔: tempfile::NamedTempFile,
}

impl 標準錯誤捕獲 {
    fn 建立() -> anyhow::Result<Self> {
        let 暫存檔 = tempfile::NamedTempFile::new().context("無法創建標準錯誤暫存檔")?;
        unsafe {
            libc::fflush(std::ptr::null_mut());
        }
        let 原始描述符 = unsafe { libc::dup(2) };
        if 原始描述符 < 0 {
            bail!("無法備份標準錯誤: {}", io::Error::last_os_error());
        }
        if let Err(錯誤) = 重定向標準錯誤(&暫存檔) {
            unsafe {
                libc::close(原始描述符);
            }
            return Err(錯誤);
        }
        Ok(Self {
            原始描述符, 暫存檔
        })
    }

    fn 讀取(&self) -> Vec<u8> {
        unsafe {
            libc::fflush(std::ptr::null_mut());
        }
        let mut 內容 = Vec::new();
        if let Ok(mut 檔) = std::fs::File::open(self.暫存檔.path()) {
            let _ = 檔.read_to_end(&mut 內容);
        }
        內容
    }
}

impl Drop for 標準錯誤捕獲 {
    fn drop(&mut self) {
        unsafe {
            libc::fflush(std::ptr::null_mut());
            libc::dup2(self.原始描述符, 2);
            libc::close(self.原始描述符);
        }
    }
}

#[cfg(unix)]
fn 重定向標準錯誤(暫存檔: &tempfile::NamedTempFile) -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    let 目標描述符 = 暫存檔.as_file().as_raw_fd();
    if unsafe { libc::dup2(目標描述符, 2) } < 0 {
        bail!("無法重定向標準錯誤: {}", io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn 重定向標準錯誤(暫存檔: &tempfile::NamedTempFile) -> anyhow::Result<()> {
    use std::os::windows::io::AsRawHandle;

    let 寫入檔 = 暫存檔.reopen().context("無法打開標準錯誤暫存檔")?;
    let 句柄 = 寫入檔.as_raw_handle() as isize;
    let 描述符 = unsafe { libc::open_osfhandle(句柄, libc::O_WRONLY | libc::O_BINARY) };
    if 描述符 < 0 {
        bail!(
            "無法爲標準錯誤暫存檔創建描述符: {}",
            io::Error::last_os_error()
        );
    }
    // 句柄所有權已移交給 CRT 描述符.
    std::mem::forget(寫入檔);
    let 結果 = unsafe { libc::dup2(描述符, 2) };
    unsafe {
        libc::close(描述符);
    }
    if 結果 < 0 {
        bail!("無法重定向標準錯誤: {}", io::Error::last_os_error());
    }
    Ok(())
}

struct Tui下載進度 {
    發送: mpsc::Sender<執行事件>,
    上次進度: std::sync::Mutex<Option<(rime_plum::下載階段, usize)>>,
}

pub(crate) fn 輸出至日誌(文字: &str) -> bool {
    let Ok(sender) = TUI日誌發送端.lock() else {
        return false;
    };
    let Some(sender) = sender.as_ref() else {
        return false;
    };
    sender.send(執行事件::輸出(文字.to_string())).is_ok()
}

pub(crate) fn 正在收集日誌() -> bool {
    TUI日誌發送端.lock().is_ok_and(|sender| sender.is_some())
}

impl 下載進度回調 for Tui下載進度 {
    fn 回報(&self, 進度: &下載進度) {
        if 進度.階段 == rime_plum::下載階段::開始 {
            if let Ok(mut 上次進度) = self.上次進度.lock() {
                *上次進度 = None;
            }
            let _ = self
                .發送
                .send(執行事件::進度(Some(format!("{}: 開始", 進度.標籤))));
        } else if 進度.階段 == rime_plum::下載階段::完成 {
            let _ = self.發送.send(執行事件::進度(None));
        } else if 進度.總數 > 0 {
            let 百分比 = 進度
                .當前
                .saturating_mul(100)
                .checked_div(進度.總數)
                .unwrap_or(0)
                .min(100);
            let 刻度 = (進度.階段, 百分比);
            let Ok(mut 上次進度) = self.上次進度.lock() else {
                return;
            };
            if *上次進度 == Some(刻度) {
                return;
            }
            *上次進度 = Some(刻度);
            let 階段 = match 進度.階段 {
                rime_plum::下載階段::傳輸中 => "傳輸中",
                rime_plum::下載階段::解算增量 => "解算增量",
                rime_plum::下載階段::檢出文件 => "檢出文件",
                _ => unreachable!(),
            };
            let 填充數 = 百分比 / 5;
            let 進度條 = format!("{}{}", "#".repeat(填充數), "-".repeat(20 - 填充數));
            let _ = self.發送.send(執行事件::進度(Some(format!(
                "[{進度條}] {百分比:>3}% {階段} ({}/{}) {} {}",
                進度.當前, 進度.總數, 進度.標籤, 進度.訊息
            ))));
        }
    }
}

const 日誌歷史容量: usize = 5000;
const 設定命令名: &str = "設定";
const 本次場地命令名: &str = "本次場地";
const 臨時名錄欄位名: &str = "臨時附加名錄";

pub(crate) struct 啓動參數 {
    pub(crate) 場地: crate::場地參數,
    pub(crate) 靜默: bool,
    pub(crate) 詳細: u8,
    pub(crate) 附加名錄: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum 焦點 {
    命令,
    表單,
    日誌,
}

#[derive(Clone)]
enum 欄位類型 {
    文字,
    多項,
    開關,
    選項(Vec<&'static str>),
}

#[derive(Clone)]
struct 欄位 {
    名稱: &'static str,
    旗標: Option<&'static str>,
    類型: 欄位類型,
    值: String,
    說明: &'static str,
}

fn 文字(名稱: &'static str, 旗標: Option<&'static str>, 說明: &'static str) -> 欄位 {
    欄位 {
        名稱,
        旗標,
        類型: 欄位類型::文字,
        值: String::new(),
        說明,
    }
}

fn 多項(名稱: &'static str, 旗標: Option<&'static str>, 說明: &'static str) -> 欄位 {
    欄位 {
        名稱,
        旗標,
        類型: 欄位類型::多項,
        值: String::new(),
        說明,
    }
}

fn 開關(名稱: &'static str, 旗標: &'static str, 說明: &'static str) -> 欄位 {
    欄位 {
        名稱,
        旗標: Some(旗標),
        類型: 欄位類型::開關,
        值: "false".into(),
        說明,
    }
}

fn 選項(
    名稱: &'static str,
    旗標: &'static str,
    候選: Vec<&'static str>,
    說明: &'static str,
) -> 欄位 {
    欄位 {
        名稱,
        旗標: Some(旗標),
        類型: 欄位類型::選項(候選),
        值: String::new(),
        說明,
    }
}

struct 命令 {
    名稱: &'static str,
    說明: &'static str,
    欄位: Vec<欄位>,
}

fn 命令列表() -> Vec<命令> {
    let 命令列表 = vec![
        命令 {
            名稱: "add",
            說明: "加入輸入方案列表",
            欄位: vec![多項("輸入方案", None, "可輸入多個方案標識")],
        },
        命令 {
            名稱: "build",
            說明: "構建輸入法固件",
            欄位: vec![],
        },
        命令 {
            名稱: "catalog add",
            說明: "向配方名錄收錄新配方包",
            欄位: vec![
                文字("配方名片或目錄", None, "如 lotem/rime-combo-jyutping; 必填"),
                文字("名錄條目標識", Some("--id"), "留空由倉庫名推導"),
                文字("中文顯示名稱", Some("--name"), "留空讀取方案中的名稱"),
                {
                    let mut 欄位 = 文字(
                        "目標名錄",
                        Some("--output"),
                        "收錄後寫回的 catalog.toml 路徑",
                    );
                    欄位.值 = "catalog.toml".into();
                    欄位
                },
                開關("跳過下載", "--no-download", "只使用本地配方緩存"),
                開關("白跑預覽", "--dry-run", "只預覽新增條目, 不寫回文件"),
                文字("倉庫域名", Some("--host"), "可留空使用默認主機"),
                文字("代理地址", Some("--proxy"), "可選下載代理"),
                文字("存取令牌", Some("--token"), "只用於本次操作"),
            ],
        },
        命令 {
            名稱: "catalog sync",
            說明: "掃描並刷新配方名錄 provides",
            欄位: vec![
                {
                    let mut 欄位 = 文字("目標名錄", None, "掃描後無損寫回的 catalog.toml 路徑");
                    欄位.值 = "catalog.toml".into();
                    欄位
                },
                開關("跳過下載", "--no-download", "只掃描本地配方緩存"),
                開關("白跑預覽", "--dry-run", "只預覽更新結果, 不寫回文件"),
                開關("僅檢查過時", "--check", "有變更時以非零退出碼結束"),
                文字("倉庫域名", Some("--host"), "可留空使用默認主機"),
                文字("代理地址", Some("--proxy"), "可選下載代理"),
                文字("存取令牌", Some("--token"), "只用於本次操作"),
            ],
        },
        命令 {
            名稱: "deploy",
            說明: "部署輸入法固件",
            欄位: vec![],
        },
        命令 {
            名稱: "download",
            說明: "下載配方包",
            欄位: vec![
                多項(
                    "配方引用",
                    None,
                    "可輸入多個配方名或 :preset; 勾選選單時作篩選詞",
                ),
                開關("使用配方選單", "--select", "打開現有的配方多選器"),
                文字("倉庫域名", Some("--host"), "可留空使用默認主機"),
                文字("代理地址", Some("--proxy"), "可選下載代理"),
                文字("存取令牌", Some("--token"), "只用於本次操作"),
            ],
        },
        命令 {
            名稱: "env",
            說明: "查詢工作區環境",
            欄位: vec![多項("變量名", None, "留空時顯示全部環境信息")],
        },
        命令 {
            名稱: "get",
            說明: "更新引擎庫",
            欄位: vec![
                文字("目標版本", None, "留空使用最新版本"),
                文字(
                    "目標前端",
                    Some("--frontend"),
                    "留空更新 rime 自身; 可選 auto, squirrel, weasel 等",
                ),
                文字("倉庫域名", Some("--host"), "可選"),
                文字("代理地址", Some("--proxy"), "可選"),
                文字("存取令牌", Some("--token"), "只用於本次操作"),
            ],
        },
        命令 {
            名稱: "install",
            說明: "安裝配方",
            欄位: vec![
                多項(
                    "配方引用",
                    None,
                    "可輸入配方名、:preset 或參數賦值; 勾選選單時作篩選詞",
                ),
                開關("跳過下載", "--no-download", "只使用本地配方緩存"),
                開關("白跑預覽", "--dry-run", "只預覽計劃，不修改文件"),
                開關("使用配方選單", "--select", "通過互動選單選擇配方"),
                開關("安裝後構建", "--build", "安裝後構建固件"),
                開關("安裝後部署", "--deploy", "安裝、構建、測試並部署"),
                文字("倉庫域名", Some("--host"), "可選"),
                文字("代理地址", Some("--proxy"), "可選"),
                文字("存取令牌", Some("--token"), "只用於本次操作"),
            ],
        },
        命令 {
            名稱: "list",
            說明: "列出可用配方",
            欄位: vec![
                多項("篩選關鍵字", None, "可輸入配方名、分類或 :preset"),
                開關("顯示詳細信息", "--long", "包含倉庫、依賴與參數"),
            ],
        },
        命令 {
            名稱: "new",
            說明: "新建配方模板",
            欄位: vec![文字("名稱或子目錄", None, "留空時在當前目錄創建")],
        },
        命令 {
            名稱: "patch",
            說明: "配置補丁",
            欄位: vec![
                文字("配置", None, "例如 default 或 weasel"),
                文字("配置紐", None, "例如 menu/page_size"),
                文字("配置值", None, "補丁值"),
            ],
        },
        命令 {
            名稱: "select",
            說明: "選擇輸入方案",
            欄位: vec![文字("方案標識", None, "寫入目標 user.yaml")],
        },
        命令 {
            名稱: "test",
            說明: "測試輸入法固件",
            欄位: vec![多項("輸入方案", None, "留空時測試全部已構建方案")],
        },
        命令 {
            名稱: 本次場地命令名,
            說明: "本次運行的全局場地覆蓋",
            欄位: vec![],
        },
        命令 {
            名稱: 設定命令名,
            說明: "公共設定/profile",
            欄位: Vec::new(),
        },
    ];
    命令列表
}

/// 把「臨時附加名錄」欄位展開成重複的 `-c` 參數.
fn 臨時名錄旗標(值: &str) -> Vec<String> {
    值.split_whitespace()
        .flat_map(|名錄| ["-c".to_string(), 名錄.to_string()])
        .collect()
}

/// 把臨時名錄併入工作區配置, 與命令行 `-c` 行爲一致 (相對路徑按當前目錄展開).
fn 疊加臨時名錄(配置: &mut 工作區配置, 值: &str) {
    let 當前目錄 = std::env::current_dir().ok();
    for 名錄 in 值.split_whitespace() {
        配置.catalogs.push(crate::規範化命令行名錄引用(
            名錄,
            當前目錄.as_deref(),
        ));
    }
}

fn 建立設定欄位(
    配置: &工作區配置,
    終端: &終端配置,
    profile值: &str,
    本次靜默: bool,
    本次詳細: u8,
) -> Vec<欄位> {
    let 名稱 = if profile值.is_empty() {
        "default"
    } else {
        profile值
    };
    let profile = 配置.profile.get(名稱).cloned().unwrap_or_default();
    let 下載 = 終端.profile.get(名稱).cloned().unwrap_or_default();
    let 路徑值 = |路徑: &Option<PathBuf>| {
        路徑
            .as_ref()
            .map(|路徑| 路徑.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let 設定文字 = |名稱: &'static str, 說明: &'static str, 值: String| {
        let mut 欄位 = 文字(名稱, None, 說明);
        欄位.值 = 值;
        欄位
    };
    let 設定開關 = |名稱: &'static str, 旗標: &'static str, 說明: &'static str, 開: bool| {
        let mut 欄位 = 開關(名稱, 旗標, 說明);
        欄位.值 = 開.to_string();
        欄位
    };
    vec![
        設定文字(
            "profile 工作區",
            "留空沿用默認 ~/.rime; 保存後套用於此 profile",
            路徑值(&profile.workspace),
        ),
        設定文字(
            "下載緩存目錄",
            "留空沿用 <工作區>/pkg",
            路徑值(&profile.download_dir),
        ),
        設定文字(
            "源碼目錄",
            "留空沿用 <工作區>/src",
            路徑值(&profile.source_dir),
        ),
        設定文字(
            "整備目錄",
            "留空沿用 <工作區>/stage",
            路徑值(&profile.staging_dir),
        ),
        設定文字(
            "部署目標目錄",
            "留空沿用 <工作區>/target",
            路徑值(&profile.target_dir),
        ),
        {
            let mut 欄位 = 選項(
                "目標前端",
                "",
                vec![
                    "",
                    "auto",
                    "squirrel",
                    "weasel",
                    "ibus-rime",
                    "fcitx-rime",
                    "fcitx5-rime",
                    "emacs-rime",
                ],
                "留空沿用默認或自動判斷",
            );
            欄位.值 = profile.frontend.unwrap_or_default();
            欄位
        },
        設定文字(
            "倉庫域名",
            "留空使用默認倉庫域名; 本次命令仍可單獨覆蓋",
            下載.host.unwrap_or_default(),
        ),
        設定文字(
            "代理地址",
            "留空不使用代理; 本次命令仍可單獨覆蓋",
            下載.proxy.unwrap_or_default(),
        ),
        設定開關(
            "靜默模式",
            "--quiet",
            "僅輸出錯誤 (本次運行, 不寫入配置)",
            本次靜默,
        ),
        {
            let mut 欄位 = 選項(
                "詳細日誌",
                "--verbose",
                vec!["關", "-v", "-vv"],
                "調試日誌級別: -v 核心, -vv 全量 (本次運行, 不寫入配置)",
            );
            欄位.值 = match 本次詳細 {
                0 => "關".into(),
                1 => "-v".into(),
                _ => "-vv".into(),
            };
            欄位
        },
    ]
}

fn 建立本次場地欄位(場地: &crate::場地參數, 附加名錄: &[String]) -> Vec<欄位> {
    let 路徑欄位 =
        |名稱: &'static str, 旗標: &'static str, 說明: &'static str, 值: &Option<PathBuf>| {
            let mut 欄位 = 文字(名稱, Some(旗標), 說明);
            欄位.值 = 值
                .as_ref()
                .map(|路徑| 路徑.to_string_lossy().into_owned())
                .unwrap_or_default();
            欄位
        };
    let 文本欄位 =
        |名稱: &'static str, 旗標: &'static str, 說明: &'static str, 值: &Option<String>| {
            let mut 欄位 = 文字(名稱, Some(旗標), 說明);
            欄位.值 = 值.clone().unwrap_or_default();
            欄位
        };
    vec![
        路徑欄位(
            "工作區",
            "--workspace",
            "留空使用啓動時工作區; 覆蓋時從新工作區讀取 profile",
            &場地.工作區,
        ),
        路徑欄位(
            "下載緩存目錄",
            "--download-dir",
            "留空沿用環境變量或工作區默認目錄",
            &場地.下載場地,
        ),
        路徑欄位(
            "源碼目錄",
            "--source-dir",
            "留空沿用環境變量或工作區默認目錄",
            &場地.源碼場地,
        ),
        路徑欄位(
            "整備目錄",
            "--staging-dir",
            "留空沿用環境變量或工作區默認目錄",
            &場地.整備場地,
        ),
        路徑欄位(
            "部署目標目錄",
            "--target-dir",
            "留空沿用環境變量或工作區默認目錄",
            &場地.目標場地,
        ),
        路徑欄位(
            "共享數據目錄",
            "--shared-data-dir",
            "留空隨前端探測或等同源碼目錄",
            &場地.共享場地,
        ),
        文本欄位(
            "目標前端",
            "--frontend",
            "留空沿用環境變量或 profile 設定",
            &場地.前端,
        ),
        {
            let mut 欄位 = 多項(
                臨時名錄欄位名,
                None,
                "本次運行臨時附加的配方名錄; 空格分隔, 支持本地 .toml/目錄或遠端倉庫",
            );
            欄位.值 = 附加名錄.join(" ");
            欄位
        },
    ]
}

struct 狀態 {
    命令: Vec<命令>,
    命令游標: usize,
    欄位游標: usize,
    焦點: 焦點,
    編輯中: bool,
    編輯值: String,
    確認中: bool,
    執行中: bool,
    執行結果: Option<String>,
    執行進度: Option<String>,
    狀態訊息: Option<String>,
    配置: 工作區配置,
    終端配置: 終端配置,
    設定欄位: Vec<欄位>,
    本次靜默: bool,
    本次詳細: u8,
    本次場地欄位: Vec<欄位>,
    終端: Parser,
    輸出歷史: Vec<String>,
    輸出當前行: String,
    輸出待定回車: bool,
    輸出待解碼: Vec<u8>,
    輸出偏移: usize,
    有輸出: bool,
    工作區: PathBuf,
    profile游標: usize,
    profile值: String,
    profile選項: Vec<String>,
    profile彈窗: Option<Profile彈窗>,
    參數: Vec<欄位>,
}

impl 狀態 {
    fn new(啓動: 啓動參數) -> anyhow::Result<Self> {
        let 工作區 = 工作場地::from(&啓動.場地).工作區;
        let (配置, 終端配置) = settings::載入(&工作區)?;
        let profile選項: Vec<String> = 配置.profile.keys().cloned().collect();
        let profile值 = match 啓動.場地.配置檔.clone() {
            Some(名稱) => {
                配置.選取配置檔(Some(&名稱))?;
                名稱
            }
            None => {
                if 配置.profile.contains_key("default") {
                    "default".into()
                } else {
                    String::new()
                }
            }
        };
        let profile游標 = profile選項
            .iter()
            .position(|p| p == &profile值)
            .unwrap_or(0);
        let 命令 = 命令列表();
        let 參數 = 命令[0].欄位.clone();
        let 本次詳細 = 啓動.詳細.min(2);
        let 設定欄位 = 建立設定欄位(&配置, &終端配置, &profile值, 啓動.靜默, 本次詳細);
        let 本次場地欄位 = 建立本次場地欄位(&啓動.場地, &啓動.附加名錄);
        Ok(Self {
            命令,
            命令游標: 0,
            欄位游標: 0,
            焦點: 焦點::命令,
            編輯中: false,
            編輯值: String::new(),
            確認中: false,
            執行中: false,
            執行結果: None,
            執行進度: None,
            狀態訊息: None,
            配置,
            終端配置,
            設定欄位,
            本次靜默: 啓動.靜默,
            本次詳細,
            本次場地欄位,
            終端: Parser::new(24, 80, 0),
            輸出歷史: Vec::new(),
            輸出當前行: String::new(),
            輸出待定回車: false,
            輸出待解碼: Vec::new(),
            輸出偏移: 0,
            有輸出: false,
            工作區,
            profile游標,
            profile值,
            profile選項,
            profile彈窗: None,
            參數,
        })
    }

    fn 切換命令(&mut self, 索引: usize) {
        if self.當前是設定() {
            self.設定欄位 = self.參數.clone();
        } else if self.當前是本次場地() {
            self.本次場地欄位 = self.參數.clone();
        }
        self.命令游標 = 索引.min(self.命令.len().saturating_sub(1));
        if self.當前是設定() {
            self.參數 = self.設定欄位.clone();
        } else if self.當前是本次場地() {
            self.參數 = self.本次場地欄位.clone();
        } else {
            self.參數 = self.命令[self.命令游標].欄位.clone();
        }
        self.欄位游標 = 0;
    }

    fn 當前是設定(&self) -> bool {
        self.命令
            .get(self.命令游標)
            .is_some_and(|命令| 命令.名稱 == 設定命令名)
    }

    fn 當前是本次場地(&self) -> bool {
        self.命令
            .get(self.命令游標)
            .is_some_and(|命令| 命令.名稱 == 本次場地命令名)
    }

    fn 顯示日誌(&self) -> bool {
        self.執行中 || self.有輸出
    }

    fn 重建設定欄位(&mut self) {
        self.設定欄位 = 建立設定欄位(
            &self.配置,
            &self.終端配置,
            &self.profile值,
            self.本次靜默,
            self.本次詳細,
        );
        if self.當前是設定() {
            let 游標 = self.欄位游標;
            self.參數 = self.設定欄位.clone();
            self.欄位游標 = 游標.min(self.參數.len().saturating_sub(1));
        }
    }

    fn 設定文字值(&self, 名稱: &str) -> String {
        self.設定欄位
            .iter()
            .find(|欄位| 欄位.名稱 == 名稱)
            .map(|欄位| 欄位.值.trim().to_string())
            .unwrap_or_default()
    }

    fn 保存設定(&mut self) -> anyhow::Result<()> {
        if self.當前是設定() {
            self.設定欄位 = self.參數.clone();
        }
        let 名稱 = if self.profile值.trim().is_empty() {
            "default".to_string()
        } else {
            self.profile值.trim().to_string()
        };
        let 路徑 = |值: String| {
            let 值 = 值.trim();
            (!值.is_empty()).then(|| PathBuf::from(值))
        };
        let 前端 = self.設定文字值("目標前端");
        let 主機 = self.設定文字值("倉庫域名");
        let 代理 = self.設定文字值("代理地址");
        let profile = 場地配置檔 {
            workspace: 路徑(self.設定文字值("profile 工作區")),
            download_dir: 路徑(self.設定文字值("下載緩存目錄")),
            source_dir: 路徑(self.設定文字值("源碼目錄")),
            staging_dir: 路徑(self.設定文字值("整備目錄")),
            target_dir: 路徑(self.設定文字值("部署目標目錄")),
            frontend: (!前端.is_empty()).then_some(前端),
        };
        let mut 配置 = self.配置.clone();
        配置.profile.insert(名稱.clone(), profile);
        let mut 終端配置 = self.終端配置.clone();
        終端配置.profile.insert(
            名稱.clone(),
            下載設定 {
                host: (!主機.is_empty()).then_some(主機),
                proxy: (!代理.is_empty()).then_some(代理),
            },
        );
        settings::保存(&self.工作區, &配置, &終端配置)?;
        self.配置 = 配置;
        self.終端配置 = 終端配置;
        if self.profile值.trim().is_empty() {
            self.profile值 = 名稱;
        }
        self.profile選項 = self.配置.profile.keys().cloned().collect();
        self.profile游標 = self
            .profile選項
            .iter()
            .position(|名稱| 名稱 == &self.profile值)
            .unwrap_or(0);
        let 游標 = self.欄位游標;
        self.重建設定欄位();
        self.欄位游標 = 游標.min(self.參數.len().saturating_sub(1));
        Ok(())
    }

    fn 自動保存設定(&mut self) {
        if !self.當前是設定() {
            return;
        }
        match self.保存設定() {
            Ok(()) => {
                self.狀態訊息 = Some(format!(
                    "已保存: {}/config.toml, tui.toml",
                    self.工作區.display()
                ));
            }
            Err(錯誤) => {
                self.狀態訊息 = Some(format!("保存設定失敗: {錯誤:#}"));
            }
        }
    }

    fn 命令參數自(&self, 參數: &[欄位], 配方覆蓋: Option<&[String]>) -> Vec<String> {
        let mut 結果 = Vec::new();
        for 欄位 in 參數 {
            if 配方覆蓋.is_some() {
                if 欄位.名稱 == "配方引用" {
                    if let Some(配方詞) = 配方覆蓋 {
                        結果.extend(配方詞.iter().cloned());
                    }
                    continue;
                }
                if 欄位.旗標 == Some("--select") {
                    continue;
                }
            }
            match &欄位.類型 {
                欄位類型::開關 if 欄位.值 == "true" => {
                    if let Some(旗標) = 欄位.旗標 {
                        結果.push(旗標.to_string());
                    }
                }
                欄位類型::選項(_) | 欄位類型::文字 if !欄位.值.trim().is_empty() => {
                    if let Some(旗標) = 欄位.旗標.filter(|旗標| !旗標.is_empty()) {
                        結果.push(旗標.to_string());
                    }
                    結果.push(欄位.值.clone());
                }
                欄位類型::多項 if !欄位.值.trim().is_empty() => {
                    if let Some(旗標) = 欄位.旗標 {
                        結果.push(旗標.to_string());
                    }
                    結果.extend(欄位.值.split_whitespace().map(str::to_string));
                }
                _ => {}
            }
        }
        let 名稱 = if self.profile值.is_empty() {
            "default"
        } else {
            &self.profile值
        };
        if let Some(下載) = self.終端配置.profile.get(名稱) {
            for (旗標, 值) in [("--host", &下載.host), ("--proxy", &下載.proxy)] {
                if 參數
                    .iter()
                    .any(|欄位| 欄位.旗標 == Some(旗標) && 欄位.值.trim().is_empty())
                {
                    if let Some(值) = 值.as_ref().filter(|值| !值.trim().is_empty()) {
                        結果.extend([旗標.to_string(), 值.clone()]);
                    }
                }
            }
        }
        結果
    }

    fn 全部參數(&self) -> Vec<String> {
        self.全部參數自(&self.參數, None)
    }

    fn 全部參數自(&self, 參數: &[欄位], 配方覆蓋: Option<&[String]>) -> Vec<String> {
        let mut 結果 = Vec::new();
        if self.本次靜默 {
            結果.push("--quiet".into());
        }
        for _ in 0..self.本次詳細 {
            結果.push("--verbose".into());
        }
        if !self.profile值.is_empty() {
            結果.extend(["--profile".into(), self.profile值.clone()]);
        }
        let 本次場地 = if self.當前是本次場地() {
            參數
        } else {
            &self.本次場地欄位
        };
        let 命令前端 = 參數
            .iter()
            .any(|欄位| 欄位.旗標 == Some("--frontend") && !欄位.值.trim().is_empty());
        for 欄位 in 本次場地 {
            if 欄位.名稱 == 臨時名錄欄位名 {
                結果.extend(臨時名錄旗標(&欄位.值));
                continue;
            }
            if 命令前端 && 欄位.旗標 == Some("--frontend") {
                continue;
            }
            let 值 = 欄位.值.trim();
            if !值.is_empty() {
                if let Some(旗標) = 欄位.旗標.filter(|旗標| !旗標.is_empty()) {
                    結果.push(旗標.to_string());
                    結果.push(值.to_string());
                }
            }
        }
        結果.extend(
            self.命令[self.命令游標]
                .名稱
                .split_whitespace()
                .map(str::to_string),
        );
        結果.extend(self.命令參數自(參數, 配方覆蓋));
        結果
    }

    fn 需要原生選配方(&self) -> bool {
        matches!(self.命令[self.命令游標].名稱, "install" | "download")
            && self
                .參數
                .iter()
                .any(|欄位| 欄位.旗標 == Some("--select") && 欄位.值 == "true")
    }

    fn 選配方篩選詞(&self) -> Vec<String> {
        self.參數
            .iter()
            .find(|欄位| 欄位.名稱 == "配方引用")
            .map(|欄位| 欄位.值.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn 本次場地參數(&self) -> crate::場地參數 {
        let 欄位列表 = if self.當前是本次場地() {
            &self.參數
        } else {
            &self.本次場地欄位
        };
        let 路徑 = |名稱: &str| {
            欄位列表
                .iter()
                .find(|欄位| 欄位.名稱 == 名稱)
                .map(|欄位| 欄位.值.trim())
                .filter(|值| !值.is_empty())
                .map(PathBuf::from)
        };
        let 前端 = 欄位列表
            .iter()
            .find(|欄位| 欄位.名稱 == "目標前端")
            .map(|欄位| 欄位.值.trim())
            .filter(|值| !值.is_empty())
            .map(str::to_string);
        crate::場地參數 {
            工作區: 路徑("工作區"),
            配置檔: (!self.profile值.trim().is_empty())
                .then(|| self.profile值.trim().to_string()),
            下載場地: 路徑("下載緩存目錄"),
            源碼場地: 路徑("源碼目錄"),
            整備場地: 路徑("整備目錄"),
            目標場地: 路徑("部署目標目錄"),
            共享場地: 路徑("共享數據目錄"),
            前端,
        }
    }

    fn 本次場地文字(&self, 名稱: &str) -> String {
        let 欄位列表 = if self.當前是本次場地() {
            &self.參數
        } else {
            &self.本次場地欄位
        };
        欄位列表
            .iter()
            .find(|欄位| 欄位.名稱 == 名稱)
            .map(|欄位| 欄位.值.trim().to_string())
            .unwrap_or_default()
    }

    fn 解析有效環境(&self) -> anyhow::Result<(工作區配置, 工作場地)> {
        let 參數 = self.本次場地參數();
        let 顯式標記 = 參數.顯式標記();
        let mut 基礎 = 工作場地::from(&參數);
        if !顯式標記.工作區 {
            let 啓動底 = 工作場地::從工作區(self.工作區.clone());
            基礎.工作區 = 啓動底.工作區;
            if !顯式標記.下載場地 {
                基礎.下載場地 = 啓動底.下載場地;
            }
            if !顯式標記.源碼場地 {
                基礎.源碼場地 = 啓動底.源碼場地;
            }
            if !顯式標記.整備場地 {
                基礎.整備場地 = 啓動底.整備場地;
            }
        }
        let 配置 = if 基礎.工作區 == self.工作區 {
            self.配置.clone()
        } else {
            settings::載入(&基礎.工作區)?.0
        };
        let mut 配置 = 配置;
        疊加臨時名錄(&mut 配置, &self.本次場地文字(臨時名錄欄位名));
        let profile = if self.profile值.trim().is_empty() {
            None
        } else {
            Some(self.profile值.as_str())
        };
        let 場地 = match 配置.選取配置檔(profile)? {
            Some(配置檔) => 配置檔.套用至(&基礎, &顯式標記),
            None => 基礎,
        };
        Ok((配置, 場地))
    }

    fn 下載執行選項(&self) -> 處方執行選項 {
        let 開啓 = |旗標: &str| {
            self.參數
                .iter()
                .any(|欄位| 欄位.旗標 == Some(旗標) && 欄位.值 == "true")
        };
        處方執行選項 {
            不下載: 開啓("--no-download"),
            白跑: 開啓("--dry-run"),
            下載參數: self.當前下載參數(),
            本地配方目錄: std::env::current_dir().ok(),
            ..Default::default()
        }
    }

    fn 當前下載參數(&self) -> 下載參數 {
        let 取值 = |旗標: &str| {
            self.參數
                .iter()
                .find(|欄位| 欄位.旗標 == Some(旗標))
                .map(|欄位| 欄位.值.trim())
                .filter(|值| !值.is_empty())
                .map(str::to_string)
        };
        let 名稱 = if self.profile值.is_empty() {
            "default"
        } else {
            &self.profile值
        };
        let profile = self.終端配置.profile.get(名稱);
        下載參數 {
            host: 取值("--host").or_else(|| profile.and_then(|下載| 下載.host.clone())),
            proxy: 取值("--proxy").or_else(|| profile.and_then(|下載| 下載.proxy.clone())),
            token: 取值("--token"),
            進度回調: None,
        }
    }

    fn 校驗必填參數(&self) -> Option<String> {
        let 缺項: Vec<&str> = match self.命令[self.命令游標].名稱 {
            "patch" => ["配置", "配置紐", "配置值"]
                .into_iter()
                .filter(|名稱| {
                    self.參數
                        .iter()
                        .find(|欄位| 欄位.名稱 == *名稱)
                        .is_none_or(|欄位| 欄位.值.trim().is_empty())
                })
                .collect(),
            "select" => ["方案標識"]
                .into_iter()
                .filter(|名稱| {
                    self.參數
                        .iter()
                        .find(|欄位| 欄位.名稱 == *名稱)
                        .is_none_or(|欄位| 欄位.值.trim().is_empty())
                })
                .collect(),
            "catalog add" => ["配方名片或目錄"]
                .into_iter()
                .filter(|名稱| {
                    self.參數
                        .iter()
                        .find(|欄位| 欄位.名稱 == *名稱)
                        .is_none_or(|欄位| 欄位.值.trim().is_empty())
                })
                .collect(),
            _ => Vec::new(),
        };
        if 缺項.is_empty() {
            None
        } else {
            Some(format!("請填寫必填參數: {}", 缺項.join(", ")))
        }
    }
}

fn 值文本(欄位: &欄位) -> String {
    match &欄位.類型 {
        欄位類型::開關 => if 欄位.值 == "true" { "開" } else { "關" }.into(),
        欄位類型::選項(候選) => {
            if 欄位.值.is_empty() {
                "未選擇".into()
            } else {
                format!(
                    "{}  (←/→ 切換)",
                    候選.iter().find(|v| **v == 欄位.值).unwrap_or(&"自定義")
                )
            }
        }
        _ => {
            if 欄位.值.is_empty() {
                "未設定".into()
            } else {
                欄位.值.clone()
            }
        }
    }
}

fn 命令名稱欄(名稱: &str) -> String {
    format!(
        " {名稱}{}",
        " ".repeat(12usize.saturating_sub(measure_text_width(名稱)))
    )
}

struct 畫面佈局 {
    頂: Rect,
    命令: Rect,
    表單: Rect,
    日誌: Option<Rect>,
    底: Rect,
}

const 窄屏寬度線: u16 = 90;

fn 計算佈局(區域: Rect, 有輸出: bool) -> 畫面佈局 {
    let 縱欄 = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(3),
        ])
        .split(區域);
    let 中間 = 縱欄[1];
    if 區域.width < 窄屏寬度線 {
        let 內容欄 = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(8),
                Constraint::Min(6),
                if 有輸出 {
                    Constraint::Min(6)
                } else {
                    Constraint::Length(0)
                },
            ])
            .split(中間);
        畫面佈局 {
            頂: 縱欄[0],
            命令: 內容欄[0],
            表單: 內容欄[1],
            日誌: 有輸出.then(|| 內容欄[2]),
            底: 縱欄[2],
        }
    } else {
        let 橫欄 = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(29), Constraint::Percentage(71)])
            .split(中間);
        let 內容欄 = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(if 有輸出 { 54 } else { 100 }),
                Constraint::Percentage(if 有輸出 { 46 } else { 0 }),
            ])
            .split(橫欄[1]);
        畫面佈局 {
            頂: 縱欄[0],
            命令: 橫欄[0],
            表單: 內容欄[0],
            日誌: 有輸出.then(|| 內容欄[1]),
            底: 縱欄[2],
        }
    }
}

fn 日誌頁長(狀態: &狀態, 佈局: &畫面佈局) -> usize {
    let Some(區域) = 佈局.日誌 else {
        return 1;
    };
    let 內高 = Block::default()
        .borders(Borders::ALL)
        .padding(Padding::uniform(1))
        .inner(區域)
        .height;
    usize::from(內高)
        .saturating_sub(usize::from(狀態.執行進度.is_some()))
        .max(1)
}

fn 表單行高(行: &Line<'static>, 寬度: u16) -> usize {
    Paragraph::new(Text::from(vec![行.clone()]))
        .wrap(Wrap { trim: true })
        .line_count(寬度)
        .max(1)
}

fn 表單滾動偏移(狀態: &狀態, 行列: &[Line<'static>], 內寬: u16, 內高: u16) -> u16 {
    if 狀態.參數.is_empty() || 行列.is_empty() || 內寬 == 0 || 內高 == 0 {
        return 0;
    }
    let 所選行 = (2 + 狀態.欄位游標).min(行列.len() - 1);
    let 所選底: usize = 行列
        .iter()
        .take(所選行 + 1)
        .map(|行| 表單行高(行, 內寬))
        .sum();
    let 總高: usize = 行列.iter().map(|行| 表單行高(行, 內寬)).sum();
    let 內高 = usize::from(內高);
    let 上限 = 總高.saturating_sub(內高);
    u16::try_from(所選底.saturating_sub(內高).min(上限)).unwrap_or(u16::MAX)
}

fn 畫面(frame: &mut Frame, 狀態: &狀態) {
    let 佈局 = 計算佈局(frame.area(), 狀態.顯示日誌());
    let 頂欄 = Paragraph::new(Line::from(vec![
        Span::styled(
            format!(" RIME v{} ", env!("CARGO_PKG_VERSION")),
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  配置工作區: {}   profile: {}",
            狀態.工作區.display(),
            if 狀態.profile值.is_empty() {
                "default"
            } else {
                &狀態.profile值
            }
        )),
    ]))
    .block(Block::default().borders(Borders::BOTTOM));
    frame.render_widget(頂欄, 佈局.頂);

    let 命令項: Vec<ListItem> = 狀態
        .命令
        .iter()
        .map(|命令| {
            let 名稱樣式 = if 命令.名稱 == 設定命令名 || 命令.名稱 == 本次場地命令名
            {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD)
            };
            ListItem::new(Line::from(vec![
                Span::styled(命令名稱欄(命令.名稱), 名稱樣式),
                Span::raw(命令.說明),
            ]))
        })
        .collect();
    let 命令表 = List::new(命令項)
        .block(
            Block::default()
                .title("命令  (↑/↓/j/k 選擇)")
                .borders(Borders::ALL)
                .border_style(if 狀態.焦點 == 焦點::命令 {
                    Style::default().fg(Color::LightCyan)
                } else {
                    Style::default()
                }),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("› ");
    let mut 命令狀態 = ListState::default().with_selected(Some(狀態.命令游標));
    frame.render_stateful_widget(命令表, 佈局.命令, &mut 命令狀態);

    let 目前命令 = &狀態.命令[狀態.命令游標];
    let mut 行列 = vec![
        Line::from(vec![
            Span::styled(
                format!("{}  ", 目前命令.名稱),
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(目前命令.說明),
        ]),
        Line::from(""),
    ];
    if 狀態.參數.is_empty() {
        行列.push(Line::from(Span::styled(
            "此命令沒有專屬參數。",
            Style::default().fg(Color::DarkGray),
        )));
    }
    let 內寬 = 佈局.表單.width.saturating_sub(2) as usize;
    let 標籤寬 = 狀態
        .參數
        .iter()
        .map(|欄位| measure_text_width(欄位.名稱))
        .max()
        .unwrap_or(12)
        .clamp(12, 24);
    let 值寬 = 內寬.saturating_sub(標籤寬 + 6);
    for (索引, 欄位) in 狀態.參數.iter().enumerate() {
        let 選中 = 狀態.焦點 == 焦點::表單 && 索引 == 狀態.欄位游標;
        let 值 = if 狀態.編輯中 && 選中 {
            format!("{}▏", 狀態.編輯值)
        } else {
            值文本(欄位)
        };
        let 標籤留白 = 標籤寬.saturating_sub(measure_text_width(欄位.名稱));
        let 值留白 = 值寬.saturating_sub(measure_text_width(&值));
        let 焦點樣式 = if 選中 {
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightGreen)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        行列.push(Line::from(vec![
            Span::styled("  ", 焦點樣式),
            Span::styled(欄位.名稱, 焦點樣式),
            Span::styled(" ".repeat(標籤留白 + 2), 焦點樣式),
            Span::styled(" ".repeat(值留白), 焦點樣式),
            Span::styled(值, 焦點樣式),
        ]));
    }
    let 表單標題 = if 狀態.當前是設定() {
        format!(
            "公共設定  (profile: {})",
            if 狀態.profile值.is_empty() {
                "default"
            } else {
                &狀態.profile值
            }
        )
    } else if 狀態.當前是本次場地() {
        "本次場地覆蓋  (僅作用於本次會話子命令)".to_string()
    } else {
        "參數表單  (Tab 切換焦點)".to_string()
    };
    let 表單偏移 = 表單滾動偏移(狀態, &行列, 內寬 as u16, 佈局.表單.height.saturating_sub(2));
    let 表單 = Paragraph::new(Text::from(行列))
        .block(
            Block::default()
                .title(表單標題)
                .borders(Borders::ALL)
                .border_style(if 狀態.焦點 == 焦點::表單 {
                    Style::default().fg(Color::LightCyan)
                } else {
                    Style::default()
                }),
        )
        .wrap(Wrap { trim: true })
        .scroll((表單偏移, 0));
    frame.render_widget(表單, 佈局.表單);
    if let Some(日誌區) = 佈局.日誌 {
        let 標題底 = 狀態.執行結果.as_deref().unwrap_or(if 狀態.執行中 {
            "執行中"
        } else {
            "執行輸出"
        });
        let 邊框樣式 = if 狀態.焦點 == 焦點::日誌 {
            Style::default().fg(Color::LightCyan)
        } else {
            Style::default()
        };
        let 基礎框 = Block::default()
            .borders(Borders::ALL)
            .border_style(邊框樣式)
            .padding(Padding::uniform(1));
        let mut 內容區 = 基礎框.inner(日誌區);
        let 有進度 = 狀態.執行進度.is_some() && 內容區.height > 0;
        if 有進度 {
            內容區.height -= 1;
        }
        let 目標行數 = usize::from(內容區.height).max(1);
        let 最大偏移 = 日誌最大偏移(狀態, 目標行數);
        let 偏移 = 狀態.輸出偏移.min(最大偏移);
        let 標題 = if 偏移 > 0 {
            format!("{標題底}  [回看 {偏移}/{最大偏移} 行]  Ctrl+End 回最新")
        } else {
            format!("{標題底}  (Ctrl+PageUp/PageDown 或滾輪查看)")
        };
        frame.render_widget(基礎框.title(標題), 日誌區);
        if let Some(進度) = &狀態.執行進度 {
            if 有進度 {
                frame.render_widget(
                    Paragraph::new(進度.as_str()).style(Style::default().fg(Color::LightCyan)),
                    Rect::new(內容區.x, 內容區.y + 內容區.height, 內容區.width, 1),
                );
            }
        }
        let 日誌行 = 日誌預覽(狀態, 目標行數);
        frame.render_widget(
            Paragraph::new(Text::from(日誌行)).wrap(Wrap { trim: false }),
            內容區,
        );
    }

    let 操作提示 = if 狀態.編輯中 {
        "Enter 保存  Esc 取消編輯"
    } else if 狀態.profile彈窗.is_some() {
        "↑/↓ 選擇  Enter 確認  n 新建  d 刪除  Esc 取消"
    } else if 狀態.執行中 {
        "PageUp/PageDown 或滾輪查看輸出; Ctrl+Home/End 跳轉"
    } else if 狀態.當前是設定() {
        "Enter/Space 編輯或切換 (即時保存)  s/Ctrl+S 保存  p profile  Tab 焦點  q 退出"
    } else if 狀態.當前是本次場地() {
        "Enter 編輯覆蓋參數  Tab 焦點  p profile  切換到具體命令後按 r 執行  q 退出"
    } else if 狀態.有輸出 {
        "Ctrl+PageUp/PageDown 或滾輪回看; Tab 切換焦點; l 到日誌; r 執行; q 退出"
    } else {
        "Tab 焦點  Enter/Space 編輯或切換  ←/→ 選項  p profile  r 執行  q 退出"
    };
    let 欄位說明 = match 狀態.焦點 {
        焦點::表單 => 狀態
            .參數
            .get(狀態.欄位游標)
            .map(|欄位| 欄位.說明)
            .unwrap_or(""),
        焦點::日誌 => "滾輪或 PageUp/PageDown 查看日誌; Ctrl+Home/End 跳至最舊/最新",
        焦點::命令 => "方向鍵切換命令; Tab 進入參數表單",
    };
    let 第二行 = 狀態.狀態訊息.as_deref().unwrap_or(欄位說明);
    let 第二行顏色 = if 狀態.狀態訊息.is_some() {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    frame.render_widget(
        Paragraph::new(Text::from(vec![
            Line::from(Span::styled(操作提示, Style::default().fg(Color::Gray))),
            Line::from(Span::styled(第二行, Style::default().fg(第二行顏色))),
        ])),
        佈局.底,
    );

    if 狀態.確認中 {
        let mut 遮蔽下一項 = false;
        let 預覽列表 = if 狀態.需要原生選配方() {
            狀態.全部參數自(&狀態.參數, Some(&["<配方選單>".into()]))
        } else {
            狀態.全部參數()
        };
        let 預覽參數 = 預覽列表
            .iter()
            .map(|項| {
                if 遮蔽下一項 {
                    遮蔽下一項 = false;
                    return "\"<redacted>\"".to_string();
                }
                if 項 == "--token" || 項 == "-t" {
                    遮蔽下一項 = true;
                    return format!("{項:?}");
                }
                if 項.starts_with("--token=") || 項.starts_with("-t=") {
                    return "--token=<redacted>".to_string();
                }
                format!("{項:?}")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let 命令列 = format!("rime {預覽參數}");
        let mut 預覽行 = vec![
            Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "執行前確認",
                    Style::default()
                        .fg(Color::LightGreen)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
            Line::from(format!("  {命令列}")),
            Line::from(""),
        ];
        if 狀態.需要原生選配方() {
            預覽行.push(Line::from(Span::styled(
                "  執行時將打開配方多選器",
                Style::default().fg(Color::Yellow),
            )));
            預覽行.push(Line::from(""));
        }
        預覽行.push(Line::from("  Enter 確認執行    Esc 返回修改"));
        // 彈窗高度按內容收緊, 避免遮擋整屏; 多留一行應對命令列折行.
        let 彈窗 = 居中固定(frame.area(), 72, 預覽行.len() as u16 + 5);
        frame.render_widget(Clear, 彈窗);
        let 文本 = Paragraph::new(Text::from(預覽行))
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .title("預覽")
                    .borders(Borders::ALL)
                    .padding(Padding::uniform(1)),
            );
        frame.render_widget(文本, 彈窗);
    }

    if let Some(ref 彈窗) = 狀態.profile彈窗 {
        profile::繪製彈窗(frame, 狀態, 彈窗);
    }
}

fn 居中固定(區域: Rect, 寬度百分比: u16, 高度: u16) -> Rect {
    let 寬 = ((u32::from(區域.width) * u32::from(寬度百分比)) / 100) as u16;
    let 寬 = 寬.max(24).min(區域.width);
    let 高 = 高度.min(區域.height);
    Rect::new(
        區域.x + 區域.width.saturating_sub(寬) / 2,
        區域.y + 區域.height.saturating_sub(高) / 2,
        寬,
        高,
    )
}

fn 轉換顏色(顏色: vt100::Color) -> Color {
    match 顏色 {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(索引) => Color::Indexed(索引),
        vt100::Color::Rgb(紅, 綠, 藍) => Color::Rgb(紅, 綠, 藍),
    }
}

fn 格樣式(格: &vt100::Cell) -> Style {
    let mut 樣式 = Style::default()
        .fg(轉換顏色(格.fgcolor()))
        .bg(轉換顏色(格.bgcolor()));
    if 格.bold() {
        樣式 = 樣式.add_modifier(Modifier::BOLD);
    }
    if 格.italic() {
        樣式 = 樣式.add_modifier(Modifier::ITALIC);
    }
    if 格.underline() {
        樣式 = 樣式.add_modifier(Modifier::UNDERLINED);
    }
    if 格.inverse() {
        樣式 = 樣式.add_modifier(Modifier::REVERSED);
    }
    樣式
}

fn 終端行(終端: &Parser, 目標行數: usize) -> Vec<Line<'static>> {
    let 畫面 = 終端.screen();
    let (列數, 欄數) = 畫面.size();
    let mut 行組 = Vec::with_capacity(usize::from(列數));
    for 列 in 0..列數 {
        let mut 段組 = Vec::new();
        let mut 文字 = String::new();
        let mut 樣式 = Style::default();
        for 欄 in 0..欄數 {
            let Some(格) = 畫面.cell(列, 欄) else {
                continue;
            };
            if 格.is_wide_continuation() {
                continue;
            }
            let 格樣式 = 格樣式(格);
            if 格樣式 != 樣式 {
                if !文字.is_empty() {
                    段組.push(Span::styled(std::mem::take(&mut 文字), 樣式));
                }
                樣式 = 格樣式;
            }
            if 格.has_contents() {
                文字.push_str(&格.contents());
            } else {
                文字.push(' ');
            }
        }
        if !文字.is_empty() {
            段組.push(Span::styled(文字, 樣式));
        }
        while let Some(最後) = 段組.last_mut() {
            let 修剪後 = 最後.content.trim_end().to_string();
            if 修剪後.len() == 最後.content.len() {
                break;
            }
            最後.content = 修剪後.into();
            if 最後.content.is_empty() {
                段組.pop();
            } else {
                break;
            }
        }
        行組.push(Line::from(段組));
    }
    while 行組
        .last()
        .map(|行| 行.spans.iter().all(|段| 段.content.trim().is_empty()))
        .unwrap_or(false)
    {
        行組.pop();
    }
    while 行組.len() < 目標行數 {
        行組.insert(0, Line::from(""));
    }
    if 行組.len() > 目標行數 {
        let 丟棄 = 行組.len() - 目標行數;
        行組.drain(..丟棄);
    }
    行組
}

fn 追加輸出(狀態: &mut 狀態, 位元組: &[u8]) {
    狀態.有輸出 = true;
    // 單進程輸出沒有 PTY 的換行轉換, VT100 換行時須顯式回到行首.
    for 片段 in 位元組.split_inclusive(|字節| *字節 == b'\n') {
        if let Some(行) = 片段.strip_suffix(b"\n") {
            狀態.終端.process(行);
            狀態.終端.process(b"\r\n");
        } else {
            狀態.終端.process(片段);
        }
    }
    狀態.輸出待解碼.extend_from_slice(位元組);
    loop {
        let (有效, 錯誤長度) = match std::str::from_utf8(&狀態.輸出待解碼) {
            Ok(文字) => {
                let 文字 = 文字.to_owned();
                狀態.輸出待解碼.clear();
                歷史餵入(狀態, &文字);
                break;
            }
            Err(錯誤) => (錯誤.valid_up_to(), 錯誤.error_len()),
        };
        if 有效 > 0 {
            let 文字 = String::from_utf8_lossy(&狀態.輸出待解碼[..有效]).into_owned();
            狀態.輸出待解碼.drain(..有效);
            歷史餵入(狀態, &文字);
        }
        match 錯誤長度 {
            Some(長度) => {
                let 長度 = 長度.min(狀態.輸出待解碼.len()).max(1);
                狀態.輸出待解碼.drain(..長度);
                歷史餵入(狀態, "\u{FFFD}");
            }
            None => break,
        }
    }
}

fn 歷史餵入(狀態: &mut 狀態, 文字: &str) {
    for 字 in 文字.chars() {
        if 狀態.輸出待定回車 {
            狀態.輸出待定回車 = false;
            if 字 == '\n' {
                歷史完成行(狀態);
                continue;
            }
            狀態.輸出當前行.clear();
        }
        match 字 {
            '\r' => 狀態.輸出待定回車 = true,
            '\n' => 歷史完成行(狀態),
            '\u{8}' => {
                狀態.輸出當前行.pop();
            }
            '\t' => 狀態.輸出當前行.push_str("    "),
            '\u{1b}' => 狀態.輸出當前行.push('\u{1b}'),
            字 if (字 as u32) < 0x20 => {}
            字 => 狀態.輸出當前行.push(字),
        }
    }
}

fn 歷史完成行(狀態: &mut 狀態) {
    let 行 = std::mem::take(&mut 狀態.輸出當前行);
    狀態.輸出歷史.push(行);
    if 狀態.輸出偏移 > 0 {
        狀態.輸出偏移 += 1;
    }
    if 狀態.輸出歷史.len() > 日誌歷史容量 {
        let 多餘 = 狀態.輸出歷史.len() - 日誌歷史容量;
        狀態.輸出歷史.drain(..多餘);
    }
    狀態.輸出偏移 = 狀態.輸出偏移.min(狀態.輸出歷史.len());
}

fn 解析歷史行(原始: &str) -> Line<'static> {
    if 原始.is_empty() {
        return Line::default();
    }
    match 原始.as_bytes().into_text() {
        Ok(文字) => 文字
            .lines
            .into_iter()
            .next()
            .unwrap_or_else(|| Line::from(原始.to_string())),
        Err(_) => Line::from(原始.to_string()),
    }
}

fn 日誌最大偏移(狀態: &狀態, 頁長: usize) -> usize {
    let 總數 = 狀態.輸出歷史.len();
    總數.saturating_sub(頁長.min(總數))
}

fn 歷史視窗(狀態: &狀態, 目標行數: usize, 偏移: usize) -> Vec<Line<'static>> {
    let 總數 = 狀態.輸出歷史.len();
    if 總數 == 0 {
        return vec![Line::default(); 目標行數];
    }
    let 結束 = 總數.saturating_sub(偏移);
    let 起點 = 結束.saturating_sub(目標行數);
    let mut 行組: Vec<Line<'static>> = 狀態.輸出歷史[起點..結束]
        .iter()
        .map(|行| 解析歷史行(行))
        .collect();
    while 行組.len() < 目標行數 {
        行組.insert(0, Line::default());
    }
    行組
}

fn 日誌預覽(狀態: &狀態, 目標行數: usize) -> Vec<Line<'static>> {
    let 偏移 = 狀態.輸出偏移.min(日誌最大偏移(狀態, 目標行數));
    if 偏移 > 0 {
        歷史視窗(狀態, 目標行數, 偏移)
    } else {
        終端行(&狀態.終端, 目標行數)
    }
}

fn 捲動日誌(狀態: &mut 狀態, 頁長: usize, 增量: isize) {
    let 最大 = 日誌最大偏移(狀態, 頁長);
    let 新偏移 = if 增量 >= 0 {
        狀態.輸出偏移.saturating_add(增量 as usize)
    } else {
        狀態.輸出偏移.saturating_sub(增量.unsigned_abs())
    };
    狀態.輸出偏移 = 新偏移.min(最大);
}

fn 日誌跳至(狀態: &mut 狀態, 頁長: usize, 最新: bool) {
    狀態.輸出偏移 = if 最新 {
        0
    } else {
        日誌最大偏移(狀態, 頁長)
    };
}

fn 編輯按鍵(狀態: &mut 狀態, 按鍵: KeyEvent) {
    match 按鍵.code {
        KeyCode::Enter => {
            if 狀態.欄位游標 < 狀態.參數.len() {
                狀態.參數[狀態.欄位游標].值 = 狀態.編輯值.clone();
                狀態.編輯中 = false;
                狀態.自動保存設定();
            }
        }
        KeyCode::Esc => 狀態.編輯中 = false,
        KeyCode::Backspace => {
            狀態.編輯值.pop();
        }
        KeyCode::Char(c) if !按鍵.modifiers.contains(KeyModifiers::CONTROL) => {
            狀態.編輯值.push(c)
        }
        _ => {}
    }
}

fn 切換焦點(狀態: &mut 狀態) {
    狀態.焦點 = match 狀態.焦點 {
        焦點::命令 => 焦點::表單,
        焦點::表單 if 狀態.有輸出 => 焦點::日誌,
        焦點::表單 => 焦點::命令,
        焦點::日誌 => 焦點::命令,
    };
}

fn 切換焦點反向(狀態: &mut 狀態) {
    狀態.焦點 = match 狀態.焦點 {
        焦點::命令 if 狀態.有輸出 => 焦點::日誌,
        焦點::命令 => 焦點::表單,
        焦點::表單 => 焦點::命令,
        焦點::日誌 => 焦點::表單,
    };
}

fn 移動命令(狀態: &mut 狀態, 增量: isize) {
    let 新游標 = if 增量 >= 0 {
        狀態.命令游標.saturating_add(增量 as usize)
    } else {
        狀態.命令游標.saturating_sub(增量.unsigned_abs())
    }
    .min(狀態.命令.len().saturating_sub(1));
    狀態.切換命令(新游標);
}

fn 移動欄位(狀態: &mut 狀態, 增量: isize) {
    if 狀態.參數.is_empty() {
        return;
    }
    let 新游標 = if 增量 >= 0 {
        狀態.欄位游標.saturating_add(增量 as usize)
    } else {
        狀態.欄位游標.saturating_sub(增量.unsigned_abs())
    }
    .min(狀態.參數.len().saturating_sub(1));
    狀態.欄位游標 = 新游標;
}

fn 處理日誌快捷(狀態: &mut 狀態, 按鍵: &KeyEvent, 佈局: &畫面佈局) -> bool {
    if 按鍵.kind == KeyEventKind::Release {
        return false;
    }
    let 頁長 = 日誌頁長(狀態, 佈局);
    match 按鍵.code {
        KeyCode::PageUp => 捲動日誌(狀態, 頁長, 頁長 as isize),
        KeyCode::PageDown => 捲動日誌(狀態, 頁長, -(頁長 as isize)),
        KeyCode::Home if 按鍵.modifiers.contains(KeyModifiers::CONTROL) => {
            日誌跳至(狀態, 頁長, false)
        }
        KeyCode::End if 按鍵.modifiers.contains(KeyModifiers::CONTROL) => {
            日誌跳至(狀態, 頁長, true)
        }
        _ => return false,
    }
    true
}

fn 處理按鍵(狀態: &mut 狀態, 按鍵: KeyEvent, 佈局: &畫面佈局) -> bool {
    if 按鍵.kind == KeyEventKind::Release {
        return false;
    }
    if 狀態.執行中 {
        return false;
    }
    狀態.狀態訊息 = None;
    if 狀態.當前是設定()
        && 按鍵.modifiers.contains(KeyModifiers::CONTROL)
        && 按鍵.code == KeyCode::Char('s')
    {
        if 狀態.編輯中 && 狀態.欄位游標 < 狀態.參數.len() {
            狀態.參數[狀態.欄位游標].值 = 狀態.編輯值.clone();
            狀態.編輯中 = false;
        }
        狀態.自動保存設定();
        return false;
    }
    if 狀態.編輯中 {
        編輯按鍵(狀態, 按鍵);
        return false;
    }
    if 狀態.profile彈窗.is_some() {
        profile::處理按鍵(狀態, 按鍵);
        return false;
    }
    if 狀態.確認中 {
        match 按鍵.code {
            KeyCode::Enter => return true,
            KeyCode::Esc => 狀態.確認中 = false,
            _ => {}
        }
        return false;
    }
    match 按鍵.code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('s') if 狀態.當前是設定() => 狀態.自動保存設定(),
        KeyCode::Tab => 切換焦點(狀態),
        KeyCode::BackTab => 切換焦點反向(狀態),
        KeyCode::PageUp | KeyCode::PageDown
            if 按鍵.modifiers.contains(KeyModifiers::CONTROL) && 狀態.顯示日誌() =>
        {
            狀態.焦點 = 焦點::日誌;
            處理日誌快捷(狀態, &按鍵, 佈局);
        }
        KeyCode::Char('l') if 狀態.顯示日誌() => 狀態.焦點 = 焦點::日誌,
        KeyCode::PageUp | KeyCode::PageDown => match 狀態.焦點 {
            焦點::日誌 => {
                處理日誌快捷(狀態, &按鍵, 佈局);
            }
            焦點::命令 => {
                let 增量 = if 按鍵.code == KeyCode::PageUp {
                    -10
                } else {
                    10
                };
                移動命令(狀態, 增量);
            }
            焦點::表單 => {
                let 增量 = if 按鍵.code == KeyCode::PageUp {
                    -10
                } else {
                    10
                };
                移動欄位(狀態, 增量);
            }
        },
        KeyCode::Home | KeyCode::End => {
            if 按鍵.modifiers.contains(KeyModifiers::CONTROL) {
                處理日誌快捷(狀態, &按鍵, 佈局);
            } else {
                match 狀態.焦點 {
                    焦點::日誌 => {
                        日誌跳至(狀態, 日誌頁長(狀態, 佈局), 按鍵.code == KeyCode::End);
                    }
                    焦點::命令 => {
                        let 增量 = if 按鍵.code == KeyCode::Home {
                            isize::MIN
                        } else {
                            isize::MAX
                        };
                        移動命令(狀態, 增量);
                    }
                    焦點::表單 => {
                        let 增量 = if 按鍵.code == KeyCode::Home {
                            isize::MIN
                        } else {
                            isize::MAX
                        };
                        移動欄位(狀態, 增量);
                    }
                }
            }
        }
        KeyCode::Char('k')
            if matches!(狀態.焦點, 焦點::命令 | 焦點::表單)
                && 按鍵.modifiers == KeyModifiers::NONE =>
        {
            match 狀態.焦點 {
                焦點::命令 => 移動命令(狀態, -1),
                焦點::表單 => 移動欄位(狀態, -1),
                焦點::日誌 => unreachable!(),
            }
        }
        KeyCode::Char('j')
            if matches!(狀態.焦點, 焦點::命令 | 焦點::表單)
                && 按鍵.modifiers == KeyModifiers::NONE =>
        {
            match 狀態.焦點 {
                焦點::命令 => 移動命令(狀態, 1),
                焦點::表單 => 移動欄位(狀態, 1),
                焦點::日誌 => unreachable!(),
            }
        }
        KeyCode::Up => match 狀態.焦點 {
            焦點::命令 => 移動命令(狀態, -1),
            焦點::表單 => 移動欄位(狀態, -1),
            焦點::日誌 => 捲動日誌(狀態, 日誌頁長(狀態, 佈局), 1),
        },
        KeyCode::Down => match 狀態.焦點 {
            焦點::命令 => 移動命令(狀態, 1),
            焦點::表單 => 移動欄位(狀態, 1),
            焦點::日誌 => 捲動日誌(狀態, 日誌頁長(狀態, 佈局), -1),
        },
        KeyCode::Left | KeyCode::Right
            if 狀態.焦點 == 焦點::表單 && 狀態.欄位游標 < 狀態.參數.len() =>
        {
            let 欄位索引 = 狀態.欄位游標;
            let 變更 = {
                let 欄位 = &mut 狀態.參數[欄位索引];
                if let 欄位類型::選項(候選) = &欄位.類型 {
                    let 當前 = 候選.iter().position(|值| *值 == 欄位.值).unwrap_or(0);
                    let 新索引 = if 按鍵.code == KeyCode::Right {
                        (當前 + 1) % 候選.len()
                    } else {
                        (當前 + 候選.len() - 1) % 候選.len()
                    };
                    欄位.值 = 候選[新索引].to_string();
                    true
                } else {
                    false
                }
            };
            if 變更 {
                同步日誌選項(狀態, 欄位索引);
                狀態.自動保存設定();
            }
        }
        KeyCode::Char('r') if 狀態.當前是設定() => {
            狀態.狀態訊息 = Some("公共設定分區請按 s 保存設定".into());
        }
        KeyCode::Char('r') if 狀態.當前是本次場地() => {
            狀態.狀態訊息 = Some("本次場地爲全局覆蓋, 請切換到具體命令後按 r 執行".into());
        }
        KeyCode::Char('r') => {
            if let Some(錯誤) = 狀態.校驗必填參數() {
                狀態.狀態訊息 = Some(錯誤);
            } else {
                狀態.確認中 = true;
            }
        }
        KeyCode::Char('p') => profile::打開彈窗(狀態),
        KeyCode::Enter | KeyCode::Char(' ')
            if 狀態.焦點 == 焦點::表單 && 狀態.欄位游標 < 狀態.參數.len() =>
        {
            let 欄位索引 = 狀態.欄位游標;
            {
                let 欄位 = &mut 狀態.參數[欄位索引];
                match &欄位.類型 {
                    欄位類型::開關 => {
                        欄位.值 = (欄位.值 != "true").to_string();
                    }
                    欄位類型::選項(候選) => {
                        if 欄位.值.is_empty() {
                            欄位.值 = 候選[0].to_string();
                        } else {
                            let 當前 = 候選.iter().position(|值| *值 == 欄位.值).unwrap_or(0);
                            欄位.值 = 候選[(當前 + 1) % 候選.len()].to_string();
                        }
                    }
                    _ => {
                        狀態.編輯中 = true;
                        狀態.編輯值 = 欄位.值.clone();
                    }
                }
            }
            if !狀態.編輯中 {
                同步日誌選項(狀態, 欄位索引);
                狀態.自動保存設定();
            }
        }
        _ => {}
    }
    false
}

fn 同步日誌選項(狀態: &mut 狀態, 欄位索引: usize) {
    let Some(旗標) = 狀態.參數[欄位索引].旗標 else {
        return;
    };
    match 旗標 {
        "--quiet" => {
            狀態.本次靜默 = 狀態.參數[欄位索引].值 == "true";
            if 狀態.本次靜默 {
                狀態.本次詳細 = 0;
                if let Some(項) = 狀態.參數.iter_mut().find(|項| 項.旗標 == Some("--verbose"))
                {
                    項.值 = "關".into();
                }
            }
        }
        "--verbose" => {
            狀態.本次詳細 = match 狀態.參數[欄位索引].值.as_str() {
                "-v" => 1,
                "-vv" => 2,
                _ => 0,
            };
            if 狀態.本次詳細 > 0 {
                狀態.本次靜默 = false;
                if let Some(項) = 狀態.參數.iter_mut().find(|項| 項.旗標 == Some("--quiet"))
                {
                    項.值 = "false".into();
                }
            }
        }
        _ => {}
    }
}

fn 命中區域(佈局: &畫面佈局, 欄: u16, 列: u16) -> Option<焦點> {
    let 在區內 = |區: Rect| {
        欄 >= 區.x
            && 欄 < 區.x.saturating_add(區.width)
            && 列 >= 區.y
            && 列 < 區.y.saturating_add(區.height)
    };
    if 在區內(佈局.命令) {
        Some(焦點::命令)
    } else if 在區內(佈局.表單) {
        Some(焦點::表單)
    } else if 佈局.日誌.is_some_and(在區內) {
        Some(焦點::日誌)
    } else {
        None
    }
}

fn 處理滑鼠(狀態: &mut 狀態, 滑鼠: MouseEvent, 佈局: &畫面佈局) -> bool {
    let 命中 = 命中區域(佈局, 滑鼠.column, 滑鼠.row);
    match 滑鼠.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let 向下 = 滑鼠.kind == MouseEventKind::ScrollDown;
            let 目標 = 命中.unwrap_or(狀態.焦點);
            if 命中.is_some() {
                狀態.焦點 = 目標;
            }
            match 目標 {
                焦點::命令 => 移動命令(狀態, if 向下 { 1 } else { -1 }),
                焦點::表單 => 移動欄位(狀態, if 向下 { 1 } else { -1 }),
                焦點::日誌 => {
                    捲動日誌(狀態, 日誌頁長(狀態, 佈局), if 向下 { -3 } else { 3 })
                }
            }
            true
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(焦點) = 命中 {
                狀態.焦點 = 焦點;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn 處理執行中事件(狀態: &mut 狀態, 事件: &Event, 佈局: &畫面佈局) -> bool {
    match 事件 {
        Event::Mouse(滑鼠) => {
            處理滑鼠(狀態, *滑鼠, 佈局);
            true
        }
        Event::Key(按鍵) => 處理日誌快捷(狀態, 按鍵, 佈局),
        _ => false,
    }
}

fn 執行並收集日誌(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    狀態: &mut 狀態,
    參數: Vec<String>,
) -> anyhow::Result<()> {
    let 尺寸 = terminal.size()?;
    let 佈局 = 計算佈局(Rect::new(0, 0, 尺寸.width, 尺寸.height), true);
    let 日誌區 = 佈局.日誌.context("執行時缺少日誌面板")?;
    let 列數 = 日誌區.height.saturating_sub(4).max(1);
    let 欄數 = 日誌區.width.saturating_sub(4).max(20);
    let 解析參數 =
        crate::命令行參數::from_iter_safe(std::iter::once("rime".to_string()).chain(參數))?;
    TUI日誌級別.store(
        if 解析參數.靜默 {
            1
        } else if 解析參數.詳細 > 0 {
            4
        } else {
            3
        },
        Ordering::Relaxed,
    );
    let (發送, 接收) = mpsc::channel::<執行事件>();
    if log::set_logger(&TUI日誌器).is_ok() {
        log::set_max_level(log::LevelFilter::Trace);
    }
    if let Ok(mut sender) = TUI日誌發送端.lock() {
        *sender = Some(發送.clone());
    }
    let 進度回調 = (!解析參數.靜默).then(|| {
        Arc::new(Tui下載進度 {
            發送: 發送.clone(),
            上次進度: std::sync::Mutex::new(None),
        }) as Arc<dyn 下載進度回調>
    });
    let 標準錯誤 = match 標準錯誤捕獲::建立() {
        Ok(捕獲) => Some(捕獲),
        Err(錯誤) => {
            let _ = 發送.send(執行事件::輸出(format!(
                "無法捕獲底層庫日誌, 終端顯示可能受影響: {錯誤:#}\n"
            )));
            None
        }
    };
    thread::spawn(move || {
        let 結果 = crate::執行命令(解析參數, 進度回調);
        let _ = 發送.send(執行事件::結束(結果));
    });

    狀態.終端 = Parser::new(列數, 欄數, 0);
    狀態.輸出歷史.clear();
    狀態.輸出當前行.clear();
    狀態.輸出待定回車 = false;
    狀態.輸出待解碼.clear();
    狀態.輸出偏移 = 0;
    狀態.有輸出 = false;
    狀態.執行中 = true;
    狀態.執行結果 = None;
    狀態.執行進度 = None;

    let 執行結果 = '執行: loop {
        terminal.draw(|frame| 畫面(frame, 狀態))?;
        loop {
            match 接收.try_recv() {
                Ok(執行事件::輸出(文字)) => 追加輸出(狀態, 文字.as_bytes()),
                Ok(執行事件::進度(進度)) => {
                    if 進度.is_none() {
                        if let Some(最後進度) = 狀態.執行進度.take() {
                            追加輸出(狀態, format!("{最後進度}\n").as_bytes());
                        }
                    }
                    狀態.執行進度 = 進度;
                }
                Ok(執行事件::結束(結果)) => {
                    break '執行 結果;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    break '執行 Err(anyhow::anyhow!("命令執行線程已結束"));
                }
            }
        }
        while event::poll(Duration::from_millis(0))? {
            let 事件 = event::read()?;
            let 尺寸 = terminal.size()?;
            let 當前佈局 = 計算佈局(Rect::new(0, 0, 尺寸.width, 尺寸.height), true);
            處理執行中事件(狀態, &事件, &當前佈局);
        }
        thread::sleep(Duration::from_millis(30));
    };

    狀態.執行中 = false;
    狀態.執行進度 = None;
    if let Some(捕獲) = 標準錯誤 {
        let 內容 = 捕獲.讀取();
        drop(捕獲);
        追加輸出(狀態, &內容);
    }
    if let Ok(mut sender) = TUI日誌發送端.lock() {
        *sender = None;
    }
    match 執行結果 {
        Ok(()) => {
            狀態.執行結果 = Some("執行完成".into());
            追加輸出(狀態, "\r\n命令執行完成.\r\n".as_bytes());
        }
        Err(錯誤) => {
            狀態.執行結果 = Some(format!("執行失敗: {錯誤:#}"));
            追加輸出(狀態, format!("\r\n命令執行失敗: {錯誤:#}\r\n").as_bytes());
        }
    }
    Ok(())
}

pub(crate) fn run(啓動: 啓動參數) -> anyhow::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("TUI 需要交互式終端");
    }
    let mut 狀態 = 狀態::new(啓動)?;
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let 循環結果 = (|| -> anyhow::Result<()> {
        loop {
            terminal.draw(|frame| 畫面(frame, &狀態))?;
            let 尺寸 = terminal.size()?;
            let 佈局 = 計算佈局(Rect::new(0, 0, 尺寸.width, 尺寸.height), 狀態.顯示日誌());
            match event::read()? {
                Event::Mouse(滑鼠) => {
                    處理滑鼠(&mut 狀態, 滑鼠, &佈局);
                }
                Event::Key(按鍵) => {
                    let 執行 = 處理按鍵(&mut 狀態, 按鍵, &佈局);
                    if 執行 {
                        if 狀態.確認中 && 按鍵.code == KeyCode::Enter {
                            狀態.確認中 = false;
                            let 參數 = if 狀態.需要原生選配方() {
                                let (配置, 場地) = 狀態.解析有效環境()?;
                                let 選項 = 狀態.下載執行選項();
                                let 篩選詞 = 狀態.選配方篩選詞();
                                let 動作 = if 狀態.命令[狀態.命令游標].名稱 == "install"
                                {
                                    "安裝"
                                } else {
                                    "下載"
                                };
                                match select::選擇配方(
                                    &mut terminal,
                                    &配置,
                                    &場地.工作區,
                                    &場地.下載場地,
                                    &選項,
                                    動作,
                                    &篩選詞,
                                )? {
                                    select::選擇結果::已選(配方詞) => {
                                        狀態.全部參數自(&狀態.參數, Some(&配方詞))
                                    }
                                    select::選擇結果::無匹配 => {
                                        狀態.狀態訊息 = Some(
                                            "名錄中未找到匹配的配方, 可清空配方引用後重試".into(),
                                        );
                                        continue;
                                    }
                                    select::選擇結果::取消 => {
                                        狀態.狀態訊息 = Some("已取消選擇".into());
                                        continue;
                                    }
                                }
                            } else {
                                狀態.全部參數()
                            };
                            執行並收集日誌(&mut terminal, &mut 狀態, 參數)?;
                        } else {
                            return Ok(());
                        }
                    }
                }
                _ => {}
            }
        }
    })();
    let 恢復結果 = disable_raw_mode()
        .and_then(|_| {
            execute!(
                terminal.backend_mut(),
                DisableMouseCapture,
                LeaveAlternateScreen
            )
        })
        .and_then(|_| terminal.show_cursor());
    循環結果?;
    恢復結果?;
    Ok(())
}

#[cfg(test)]
mod 測試 {
    use super::*;

    fn 測試狀態() -> 狀態 {
        let 命令 = 命令列表();
        let 參數 = 命令[0].欄位.clone();
        let 配置 = 工作區配置::default();
        let 終端配置 = 終端配置::default();
        let 設定欄位 = 建立設定欄位(&配置, &終端配置, "", false, 0);
        let 本次場地欄位 = 建立本次場地欄位(&crate::場地參數::default(), &[]);
        狀態 {
            命令,
            命令游標: 0,
            欄位游標: 0,
            焦點: 焦點::命令,
            編輯中: false,
            編輯值: String::new(),
            確認中: false,
            執行中: false,
            執行結果: None,
            執行進度: None,
            狀態訊息: None,
            配置,
            終端配置,
            設定欄位,
            本次靜默: false,
            本次詳細: 0,
            本次場地欄位,
            終端: Parser::new(10, 40, 0),
            輸出歷史: Vec::new(),
            輸出當前行: String::new(),
            輸出待定回車: false,
            輸出待解碼: Vec::new(),
            輸出偏移: 0,
            有輸出: false,
            工作區: PathBuf::from("/tmp/rime-test"),
            profile游標: 0,
            profile值: String::new(),
            profile選項: Vec::new(),
            profile彈窗: None,
            參數,
        }
    }

    fn 按鍵(代碼: KeyCode, 修飾: KeyModifiers) -> KeyEvent {
        KeyEvent::new(代碼, 修飾)
    }

    #[test]
    fn 命令名稱按終端顯示寬度對齊() {
        let 英文欄 = 命令名稱欄("download");
        let 中文欄 = 命令名稱欄(設定命令名);
        assert_eq!(measure_text_width(&英文欄), measure_text_width(&中文欄));
    }

    #[test]
    fn 命令焦點可用_jk_上下移動() {
        let mut 狀態 = 測試狀態();
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), false);

        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('j'), KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.命令游標, 1);
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('k'), KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.命令游標, 0);
    }

    #[test]
    fn 參數焦點可用_jk_上下移動() {
        let mut 狀態 = 測試狀態();
        狀態.切換命令(3);
        狀態.焦點 = 焦點::表單;
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), false);

        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('j'), KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.欄位游標, 1);
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('k'), KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.欄位游標, 0);
    }

    fn 滑鼠(種類: MouseEventKind, 區: Rect) -> MouseEvent {
        MouseEvent {
            kind: 種類,
            column: 區.x + 1,
            row: 區.y + 1,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn 輸出歷史可回看彩色並保留最新畫面() {
        let mut 狀態 = 測試狀態();
        for 索引 in 0..30 {
            追加輸出(
                &mut 狀態,
                format!("\x1b[32mline-{索引:02}\x1b[0m\r\n").as_bytes(),
            );
        }
        assert!(狀態.有輸出);
        assert_eq!(狀態.輸出歷史.len(), 30);
        assert!(!狀態.終端.screen().contents().contains("line-00"));

        捲動日誌(&mut 狀態, 5, 100);
        assert_eq!(狀態.輸出偏移, 25);
        let 行組 = 日誌預覽(&狀態, 5);
        assert_eq!(行組[0].to_string(), "line-00");
        assert_eq!(行組[0].spans[0].style.fg, Some(Color::Green));

        日誌跳至(&mut 狀態, 5, true);
        assert_eq!(狀態.輸出偏移, 0);
        assert!(狀態.終端.screen().contents().contains("line-29"));
    }

    #[test]
    fn 回車進度覆寫只留下最終行() {
        let mut 狀態 = 測試狀態();
        追加輸出(&mut 狀態, b"progress 10%\rprogress 20%\r\n");
        assert_eq!(狀態.輸出歷史, vec!["progress 20%".to_string()]);
    }

    #[test]
    fn 單進程換行保持行首與原有縮排() {
        let mut 狀態 = 測試狀態();
        for 片段 in ["第一行\n", "\x1b[32m第二行\x1b[0m\n  縮排\r", "\n末行\n"] {
            追加輸出(&mut 狀態, 片段.as_bytes());
        }
        assert_eq!(
            狀態.終端.screen().contents(),
            "第一行\n第二行\n  縮排\n末行"
        );
        assert_eq!(
            狀態.輸出歷史,
            ["第一行", "\x1b[32m第二行\x1b[0m", "  縮排", "末行"]
        );
        assert_eq!(
            狀態.終端.screen().cell(1, 0).unwrap().fgcolor(),
            vt100::Color::Idx(2)
        );
    }

    #[test]
    fn git進度階段切換與完成事件獨立於日誌() {
        let (發送, 接收) = mpsc::channel();
        let 回調 = Tui下載進度 {
            發送,
            上次進度: std::sync::Mutex::new(None),
        };
        let mut 進度 = 下載進度 {
            階段: rime_plum::下載階段::開始,
            標籤: "rime/test".into(),
            當前: 0,
            總數: 0,
            已收字節: 0,
            訊息: String::new(),
        };
        回調.回報(&進度);
        assert!(matches!(接收.try_recv().unwrap(), 執行事件::進度(Some(_))));
        進度.階段 = rime_plum::下載階段::傳輸中;
        進度.當前 = 50;
        進度.總數 = 100;
        回調.回報(&進度);
        let 執行事件::進度(Some(文字)) = 接收.try_recv().unwrap() else {
            panic!("應收到進度事件");
        };
        assert!(文字.contains("[##########----------]  50% 傳輸中"));
        回調.回報(&進度);
        assert!(matches!(接收.try_recv(), Err(mpsc::TryRecvError::Empty)));
        進度.階段 = rime_plum::下載階段::解算增量;
        回調.回報(&進度);
        assert!(
            matches!(接收.try_recv().unwrap(), 執行事件::進度(Some(文字)) if 文字.contains("解算增量"))
        );
        進度.當前 = 100;
        回調.回報(&進度);
        assert!(
            matches!(接收.try_recv().unwrap(), 執行事件::進度(Some(文字)) if 文字.contains("100%"))
        );
        回調.回報(&進度);
        assert!(matches!(接收.try_recv(), Err(mpsc::TryRecvError::Empty)));
        進度.階段 = rime_plum::下載階段::完成;
        進度.總數 = 0;
        回調.回報(&進度);
        assert!(matches!(接收.try_recv().unwrap(), 執行事件::進度(None)));
    }

    #[test]
    fn 進度與最新日誌在窄面板中同時顯示() {
        let mut 狀態 = 測試狀態();
        狀態.執行中 = true;
        狀態.執行進度 = Some(format!(
            "[##########----------]  50% {}",
            "long-repository/".repeat(20)
        ));
        追加輸出(&mut 狀態, b"first-log\nlatest-log\n");
        for 寬度 in [70, 120] {
            let mut 終端 = Terminal::new(ratatui::backend::TestBackend::new(寬度, 40)).unwrap();
            終端.draw(|frame| 畫面(frame, &狀態)).unwrap();
            let 畫面文字: String = 終端
                .backend()
                .buffer()
                .content
                .iter()
                .map(|格| 格.symbol())
                .collect();
            assert!(畫面文字.contains("first-log"));
            assert!(畫面文字.contains("latest-log"));
            assert!(畫面文字.contains("[##########----------]  50%"));
        }
        assert_eq!(狀態.輸出歷史, ["first-log", "latest-log"]);
    }

    #[test]
    fn 滾動按區域分發且日誌可獨立回看() {
        let mut 狀態 = 測試狀態();
        for 索引 in 0..20 {
            追加輸出(&mut 狀態, format!("log-{索引}\r\n").as_bytes());
        }
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), true);
        狀態.切換命令(3);

        處理滑鼠(
            &mut 狀態,
            滑鼠(MouseEventKind::ScrollDown, 佈局.表單),
            &佈局,
        );
        assert_eq!(狀態.焦點, 焦點::表單);
        assert_eq!(狀態.欄位游標, 1);
        assert_eq!(狀態.輸出偏移, 0);

        處理滑鼠(
            &mut 狀態,
            滑鼠(MouseEventKind::ScrollDown, 佈局.命令),
            &佈局,
        );
        assert_eq!(狀態.焦點, 焦點::命令);
        assert_eq!(狀態.命令游標, 4);
        assert_eq!(狀態.輸出偏移, 0);

        let 日誌區 = 佈局.日誌.expect("有輸出時應有日誌面板");
        處理滑鼠(&mut 狀態, 滑鼠(MouseEventKind::ScrollUp, 日誌區), &佈局);
        assert_eq!(狀態.焦點, 焦點::日誌);
        assert_eq!(狀態.輸出偏移, 3);

        處理按鍵(&mut 狀態, 按鍵(KeyCode::Tab, KeyModifiers::NONE), &佈局);
        assert_eq!(狀態.焦點, 焦點::命令);
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Tab, KeyModifiers::NONE), &佈局);
        assert_eq!(狀態.焦點, 焦點::表單);
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Tab, KeyModifiers::NONE), &佈局);
        assert_eq!(狀態.焦點, 焦點::日誌);
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::PageDown, KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.輸出偏移, 0);
    }

    #[test]
    fn 命令執行期間滑鼠滾輪仍可回看日誌() {
        let mut 狀態 = 測試狀態();
        for 索引 in 0..40 {
            追加輸出(&mut 狀態, format!("log-{索引}\n").as_bytes());
        }
        狀態.執行中 = true;
        狀態.執行進度 = Some("[##########----------] 50% cloning".into());
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), true);
        let 日誌區 = 佈局.日誌.expect("執行時應顯示日誌區");
        let 事件 = Event::Mouse(滑鼠(MouseEventKind::ScrollUp, 日誌區));

        assert!(處理執行中事件(&mut 狀態, &事件, &佈局));
        assert_eq!(狀態.焦點, 焦點::日誌);
        assert!(狀態.輸出偏移 > 0);
        assert_eq!(狀態.輸出偏移, (40 - 日誌頁長(&狀態, &佈局)).min(3));
    }

    #[test]
    fn 設定欄位從配置載入() {
        let mut 配置 = 工作區配置::default();
        配置.profile.insert(
            "default".into(),
            場地配置檔 {
                workspace: Some(PathBuf::from("/tmp/rime-ws")),
                frontend: Some("auto".into()),
                ..場地配置檔::default()
            },
        );
        let mut 終端配置 = 終端配置::default();
        終端配置.profile.insert(
            "default".into(),
            下載設定 {
                host: Some("gh-proxy.com/https://github.com".into()),
                proxy: Some("http://127.0.0.1:7890".into()),
            },
        );
        let 欄位 = 建立設定欄位(&配置, &終端配置, "default", true, 0);
        let 值 = |名稱: &str| {
            欄位
                .iter()
                .find(|欄位| 欄位.名稱 == 名稱)
                .unwrap()
                .值
                .clone()
        };
        assert_eq!(值("profile 工作區"), "/tmp/rime-ws");
        assert_eq!(值("目標前端"), "auto");
        assert_eq!(值("倉庫域名"), "gh-proxy.com/https://github.com");
        assert_eq!(值("代理地址"), "http://127.0.0.1:7890");
        assert_eq!(值("靜默模式"), "true");
        assert_eq!(值("詳細日誌"), "關");

        let 欄位_vv = 建立設定欄位(&配置, &終端配置, "default", false, 2);
        assert_eq!(
            欄位_vv
                .iter()
                .find(|欄位| 欄位.名稱 == "詳細日誌")
                .unwrap()
                .值,
            "-vv"
        );
    }

    #[test]
    fn 設定分區保存到工作區配置() {
        let 工作區 = std::env::temp_dir().join(format!(
            "rime-tui-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&工作區);
        let mut 狀態 = 測試狀態();
        狀態.工作區 = 工作區.clone();
        let 設定索引 = 狀態.命令.len() - 1;
        狀態.切換命令(設定索引);
        assert!(狀態.當前是設定());
        for 欄位 in &mut 狀態.參數 {
            match 欄位.名稱 {
                "profile 工作區" => 欄位.值 = "/tmp/rime-ws".into(),
                "下載緩存目錄" => 欄位.值 = "/tmp/rime-pkg".into(),
                "目標前端" => 欄位.值 = "auto".into(),
                "倉庫域名" => 欄位.值 = "example.com".into(),
                "代理地址" => 欄位.值 = "http://127.0.0.1:7890".into(),
                _ => {}
            }
        }
        assert!(狀態.保存設定().is_ok());
        assert_eq!(狀態.profile值, "default");
        let (配置, 終端配置) = settings::載入(&工作區).unwrap();
        let profile = 配置.profile.get("default").expect("default profile");
        assert_eq!(profile.workspace, Some(PathBuf::from("/tmp/rime-ws")));
        assert_eq!(profile.download_dir, Some(PathBuf::from("/tmp/rime-pkg")));
        assert_eq!(profile.frontend.as_deref(), Some("auto"));
        let 下載 = 終端配置.profile.get("default").unwrap();
        assert_eq!(下載.host.as_deref(), Some("example.com"));
        assert_eq!(下載.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(工作區配置::從工作區載入(&工作區).unwrap(), 配置);
        assert_eq!(狀態.設定文字值("profile 工作區"), "/tmp/rime-ws");
        // 重複保存可替換現有文件, 且清空公共下載設定後不再沿用舊值.
        for 欄位 in &mut 狀態.參數 {
            if matches!(欄位.名稱, "倉庫域名" | "代理地址") {
                欄位.值.clear();
            }
        }
        狀態.保存設定().unwrap();
        let (_, 終端配置) = settings::載入(&工作區).unwrap();
        assert_eq!(終端配置.profile["default"], 下載設定::default());
        let _ = std::fs::remove_dir_all(&工作區);
    }

    #[test]
    fn 切換命令保留設定表單編輯() {
        let mut 狀態 = 測試狀態();
        let 設定索引 = 狀態.命令.len() - 1;
        狀態.切換命令(設定索引);
        if let Some(欄位) = 狀態
            .參數
            .iter_mut()
            .find(|欄位| 欄位.名稱 == "profile 工作區")
        {
            欄位.值 = "/tmp/edited".into();
        }
        狀態.切換命令(0);
        assert!(!狀態.當前是設定());
        狀態.切換命令(設定索引);
        assert_eq!(狀態.設定文字值("profile 工作區"), "/tmp/edited");
    }

    #[test]
    fn 全局運行選項加入命令參數() {
        let mut 狀態 = 測試狀態();
        狀態.本次靜默 = true;
        狀態.profile值 = "default".into();
        let 參數 = 狀態.全部參數();
        assert!(參數.contains(&"--quiet".to_string()));
        assert!(參數.contains(&"--profile".to_string()));
        assert!(參數.contains(&"default".to_string()));
        assert!(參數.contains(&"add".to_string()));
    }

    #[test]
    fn 公共下載設定轉成參數且命令表單優先() {
        use structopt::StructOpt;

        let mut 狀態 = 測試狀態();
        狀態.終端配置.profile.insert(
            "default".into(),
            下載設定 {
                host: Some("profile.example.com".into()),
                proxy: Some("http://127.0.0.1:7890".into()),
            },
        );
        for 命令名 in ["download", "get", "install", "catalog add", "catalog sync"] {
            let 索引 = 狀態
                .命令
                .iter()
                .position(|命令| 命令.名稱 == 命令名)
                .unwrap();
            狀態.切換命令(索引);
            for 覆蓋 in [false, true] {
                for 欄位 in &mut 狀態.參數 {
                    if 欄位.名稱 == "配方名片或目錄" {
                        欄位.值 = "lotem/rime-combo-jyutping".into();
                    }
                    if 覆蓋 {
                        match 欄位.旗標 {
                            Some("--host") => 欄位.值 = "command.example.com".into(),
                            Some("--token") => 欄位.值 = "test-token".into(),
                            _ => {}
                        }
                    }
                }
                let 參數 = 狀態.全部參數();
                let 命令 = crate::命令行參數::from_iter_safe(
                    std::iter::once("rime".to_string()).chain(參數),
                )
                .unwrap();
                let 下載 = match 命令.命令 {
                    crate::子命令::Download { 下載選項, .. }
                    | crate::子命令::Get { 下載選項, .. }
                    | crate::子命令::Install { 下載選項, .. } => 下載選項,
                    crate::子命令::Catalog {
                        子命令: crate::名錄子命令::Add { 下載選項, .. },
                    }
                    | crate::子命令::Catalog {
                        子命令: crate::名錄子命令::Sync { 下載選項, .. },
                    } => 下載選項,
                    _ => unreachable!(),
                };
                assert_eq!(
                    下載.host.as_deref(),
                    Some(if 覆蓋 {
                        "command.example.com"
                    } else {
                        "profile.example.com"
                    })
                );
                assert_eq!(下載.proxy.as_deref(), Some("http://127.0.0.1:7890"));
                assert_eq!(下載.token.as_deref(), 覆蓋.then_some("test-token"));
            }
        }
        for 命令名 in ["list", "build", "env", "new"] {
            let 索引 = 狀態
                .命令
                .iter()
                .position(|命令| 命令.名稱 == 命令名)
                .unwrap();
            狀態.切換命令(索引);
            let 參數 = 狀態.全部參數();
            assert!(!參數
                .iter()
                .any(|參數| matches!(參數.as_str(), "--host" | "--proxy")));
            assert!(crate::命令行參數::from_iter_safe(
                std::iter::once("rime".to_string()).chain(參數),
            )
            .is_ok());
        }
    }

    #[test]
    fn 名錄同步命令拆成子命令詞並生成參數() {
        use structopt::StructOpt;

        let mut 狀態 = 測試狀態();
        let 索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "catalog sync")
            .unwrap();
        狀態.切換命令(索引);
        for 欄位 in &mut 狀態.參數 {
            if 欄位.旗標 == Some("--dry-run") {
                欄位.值 = "true".into();
            }
        }
        let 參數 = 狀態.全部參數();
        assert!(參數.windows(2).any(|詞| 詞 == ["catalog", "sync"]));
        let 解析 =
            crate::命令行參數::from_iter_safe(std::iter::once("rime".to_string()).chain(參數))
                .unwrap();
        match 解析.命令 {
            crate::子命令::Catalog {
                子命令: crate::名錄子命令::Sync { path, 白跑, .. },
            } => {
                assert_eq!(path, PathBuf::from("catalog.toml"));
                assert!(白跑);
            }
            _ => panic!("預期 catalog sync"),
        }
    }

    #[test]
    fn 名錄收錄必填校驗與輸出參數() {
        use structopt::StructOpt;

        let mut 狀態 = 測試狀態();
        let 索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "catalog add")
            .unwrap();
        狀態.切換命令(索引);
        assert!(狀態
            .校驗必填參數()
            .is_some_and(|訊息| 訊息.contains("配方名片或目錄")));
        for 欄位 in &mut 狀態.參數 {
            match 欄位.名稱 {
                "配方名片或目錄" => 欄位.值 = "lotem/rime-combo-jyutping".into(),
                "名錄條目標識" => 欄位.值 = "combo".into(),
                _ => {}
            }
        }
        assert!(狀態.校驗必填參數().is_none());
        let 參數 = 狀態.全部參數();
        assert!(參數.windows(2).any(|詞| 詞 == ["--output", "catalog.toml"]));
        let 解析 =
            crate::命令行參數::from_iter_safe(std::iter::once("rime".to_string()).chain(參數))
                .unwrap();
        match 解析.命令 {
            crate::子命令::Catalog {
                子命令:
                    crate::名錄子命令::Add {
                        source, id, output, ..
                    },
            } => {
                assert_eq!(source, "lotem/rime-combo-jyutping");
                assert_eq!(id.as_deref(), Some("combo"));
                assert_eq!(output, PathBuf::from("catalog.toml"));
            }
            _ => panic!("預期 catalog add"),
        }
    }

    #[test]
    fn 臨時名錄以重複_c_傳遞並併入選單配置() {
        use structopt::StructOpt;

        let mut 狀態 = 測試狀態();
        let 本次索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == 本次場地命令名)
            .unwrap();
        狀態.切換命令(本次索引);
        if let Some(欄位) = 狀態
            .參數
            .iter_mut()
            .find(|欄位| 欄位.名稱 == 臨時名錄欄位名)
        {
            欄位.值 = "extra.toml rime/rime-prelude".into();
        }
        狀態.切換命令(0);
        let 參數 = 狀態.全部參數();
        assert!(參數.windows(2).any(|詞| 詞 == ["-c", "extra.toml"]));
        assert!(參數.windows(2).any(|詞| 詞 == ["-c", "rime/rime-prelude"]));
        let 解析 =
            crate::命令行參數::from_iter_safe(std::iter::once("rime".to_string()).chain(參數))
                .unwrap();
        assert_eq!(解析.附加名錄, ["extra.toml", "rime/rime-prelude"]);

        let (配置, _) = 狀態.解析有效環境().unwrap();
        assert!(配置
            .catalogs
            .iter()
            .any(|名錄| 名錄.ends_with("extra.toml")));
        assert!(配置.catalogs.iter().any(|名錄| 名錄 == "rime/rime-prelude"));
    }

    #[test]
    fn 啓動附加名錄填入本次場地欄位() {
        let 欄位 = 建立本次場地欄位(
            &crate::場地參數::default(),
            &["a.toml".into(), "rime/rime-prelude".into()],
        );
        let 臨時 = 欄位
            .iter()
            .find(|欄位| 欄位.名稱 == 臨時名錄欄位名)
            .unwrap();
        assert_eq!(臨時.值, "a.toml rime/rime-prelude");
    }

    #[test]
    fn 原生配方選擇替換配方欄並移除選單旗標() {
        use structopt::StructOpt;

        let mut 狀態 = 測試狀態();
        let 索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "install")
            .unwrap();
        狀態.切換命令(索引);
        if let Some(欄位) = 狀態.參數.iter_mut().find(|欄位| 欄位.名稱 == "配方引用")
        {
            欄位.值 = ":preset".into();
        }
        if let Some(欄位) = 狀態
            .參數
            .iter_mut()
            .find(|欄位| 欄位.旗標 == Some("--select"))
        {
            欄位.值 = "true".into();
        }
        assert!(狀態.需要原生選配方());
        assert_eq!(狀態.選配方篩選詞(), vec![":preset".to_string()]);

        let 配方詞 = vec![
            ":octagram".to_string(),
            "schema=luna_pinyin".to_string(),
            "prelude".to_string(),
        ];
        let 參數 = 狀態.全部參數自(&狀態.參數, Some(&配方詞));
        assert!(!參數.iter().any(|參數| 參數 == "--select"));
        let 命令 =
            crate::命令行參數::from_iter_safe(std::iter::once("rime".to_string()).chain(參數))
                .unwrap();
        match 命令.命令 {
            crate::子命令::Install {
                recipes, 選單, ..
            } => {
                assert_eq!(recipes, 配方詞);
                assert!(!選單);
            }
            _ => unreachable!(),
        }

        // 普通命令不觸發原生選擇
        狀態.切換命令(0);
        assert!(!狀態.需要原生選配方());
    }

    #[test]
    fn 切換_profile_時同步切換公共下載設定() {
        let mut 狀態 = 測試狀態();
        狀態.profile選項 = vec!["default".into(), "editor".into()];
        狀態.profile值 = "default".into();
        狀態.終端配置.profile.insert(
            "editor".into(),
            下載設定 {
                host: Some("editor.example.com".into()),
                proxy: None,
            },
        );
        let 索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "download")
            .unwrap();
        狀態.切換命令(索引);
        assert!(!狀態.全部參數().contains(&"--host".to_string()));
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), false);
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('p'), KeyModifiers::NONE),
            &佈局,
        );
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Down, KeyModifiers::NONE), &佈局);
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Enter, KeyModifiers::NONE), &佈局);
        assert!(狀態
            .全部參數()
            .windows(2)
            .any(|參數| 參數 == ["--host", "editor.example.com"]));
        assert_eq!(狀態.設定文字值("倉庫域名"), "editor.example.com");
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('p'), KeyModifiers::NONE),
            &佈局,
        );
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Up, KeyModifiers::NONE), &佈局);
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Enter, KeyModifiers::NONE), &佈局);
        assert!(!狀態.全部參數().contains(&"--host".to_string()));
    }

    #[test]
    fn 設定開關修改會即時落盤() {
        let 工作區 = std::env::temp_dir().join(format!(
            "rime-tui-autosave-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&工作區);
        let mut 狀態 = 測試狀態();
        狀態.工作區 = 工作區.clone();
        let 設定索引 = 狀態.命令.len() - 1;
        狀態.切換命令(設定索引);
        狀態.焦點 = 焦點::表單;
        狀態.欄位游標 = 狀態
            .參數
            .iter()
            .position(|欄位| 欄位.名稱 == "靜默模式")
            .expect("設定分區應有靜默模式");
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), 狀態.顯示日誌());
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Enter, KeyModifiers::NONE), &佈局);
        assert!(狀態.本次靜默);
        assert!(狀態.狀態訊息.is_some());
        let 配置 = 工作區配置::從工作區載入(&工作區).unwrap();
        assert!(配置.profile.contains_key("default"));
        let _ = std::fs::remove_dir_all(&工作區);
    }

    #[test]
    fn 任意焦點可用_l_與_ctrl_pageup_回看日誌() {
        let mut 狀態 = 測試狀態();
        for 索引 in 0..30 {
            追加輸出(&mut 狀態, format!("log-{索引}\r\n").as_bytes());
        }
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), true);
        狀態.焦點 = 焦點::表單;
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('l'), KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.焦點, 焦點::日誌);
        assert_eq!(狀態.輸出偏移, 0);

        狀態.焦點 = 焦點::表單;
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::PageUp, KeyModifiers::CONTROL),
            &佈局,
        );
        assert_eq!(狀態.焦點, 焦點::日誌);
        assert!(狀態.輸出偏移 > 0);
    }

    #[test]
    fn 佈局窄屏時切換上下三分區() {
        let 寬屏 = 計算佈局(Rect::new(0, 0, 120, 40), true);
        let 窄屏 = 計算佈局(Rect::new(0, 0, 80, 40), true);
        assert_eq!(寬屏.命令.x, 0);
        assert_eq!(寬屏.表單.y, 寬屏.命令.y, "寬屏下命令與表單應左右並排");
        assert!(寬屏.表單.x > 寬屏.命令.x, "寬屏下命令居左、表單居右");
        assert!(窄屏.命令.width > 窄屏.命令.height, "窄屏下命令應上置");
        assert!(窄屏.表單.y > 窄屏.命令.y, "窄屏下命令與表單應上下堆疊");
        assert_eq!(窄屏.命令.x, 0);
        assert_eq!(窄屏.表單.width, 窄屏.命令.width, "窄屏下各區佔滿全寬");
        assert_eq!(窄屏.頂.height, 3);
        assert_eq!(窄屏.底.height, 3);
        assert!(窄屏.表單.y > 窄屏.命令.y);
        assert_eq!(窄屏.表單.x, 0);
        let 日誌 = 窄屏.日誌.expect("有輸出時窄屏仍應有日誌");
        assert!(日誌.y > 窄屏.表單.y);
        assert_eq!(日誌.x, 0);
        let 無輸出 = 計算佈局(Rect::new(0, 0, 80, 40), false);
        assert!(無輸出.日誌.is_none());
        assert_eq!(
            無輸出.表單.height,
            無輸出
                .底
                .y
                .saturating_sub(無輸出.命令.y + 無輸出.命令.height),
            "窄屏無輸出時表單應佔滿命令以下全部空間"
        );
    }

    #[test]
    fn 有日誌且高度不足時表單可滾動到末項() {
        let mut 狀態 = 測試狀態();
        狀態.有輸出 = true;
        let 安裝索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "install")
            .expect("應有 install 命令");
        狀態.切換命令(安裝索引);
        狀態.焦點 = 焦點::表單;
        狀態.欄位游標 = 狀態.參數.len() - 1;
        let 末項名 = 狀態.參數.last().expect("install 應有參數").名稱;
        let 佈局 = 計算佈局(Rect::new(0, 0, 100, 20), true);
        assert!(
            佈局.表單.height < 狀態.參數.len() as u16 + 2,
            "測試前提: 表單高度不足以顯示全部參數"
        );

        let mut 終端 = Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        終端.draw(|frame| 畫面(frame, &狀態)).unwrap();
        let 畫面文字: String = 終端
            .backend()
            .buffer()
            .content
            .iter()
            .map(|格| 格.symbol())
            .collect();
        let 緊湊: String = 畫面文字.chars().filter(|字| !字.is_whitespace()).collect();
        assert!(緊湊.contains(末項名), "末項 {末項名} 應滾動進可見區");
    }

    #[test]
    fn 設定分區仍顯示日誌並可聚焦() {
        let mut 狀態 = 測試狀態();
        追加輸出(&mut 狀態, b"output\r\n");
        let 設定索引 = 狀態.命令.len() - 1;
        狀態.切換命令(設定索引);
        assert!(狀態.當前是設定());
        assert!(狀態.顯示日誌());
        狀態.焦點 = 焦點::表單;
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), 狀態.顯示日誌());
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Tab, KeyModifiers::NONE), &佈局);
        assert_eq!(狀態.焦點, 焦點::日誌);
    }

    #[test]
    fn 命令區接收到滾動時不干擾日誌() {
        let mut 狀態 = 測試狀態();
        for 索引 in 0..5 {
            追加輸出(&mut 狀態, format!("log-{索引}\r\n").as_bytes());
        }
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), true);
        處理滑鼠(
            &mut 狀態,
            滑鼠(MouseEventKind::Down(MouseButton::Left), 佈局.命令),
            &佈局,
        );
        assert_eq!(狀態.焦點, 焦點::命令);
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::PageDown, KeyModifiers::NONE),
            &佈局,
        );
        assert_eq!(狀態.輸出偏移, 0);
    }

    #[test]
    fn tui_子命令可解析前後位置的全局場地參數() {
        use structopt::StructOpt;

        for 參數組 in [
            ["rime", "--workspace", "/tmp/ws1", "--quiet", "tui"],
            ["rime", "tui", "--workspace", "/tmp/ws1", "--quiet"],
        ] {
            let 解析 = crate::命令行參數::from_iter_safe(參數組).unwrap();
            assert!(matches!(解析.命令, crate::子命令::Tui));
            assert_eq!(解析.場地.工作區, Some(PathBuf::from("/tmp/ws1")));
            assert!(解析.靜默);
        }

        let 解析 = crate::命令行參數::from_iter_safe([
            "rime",
            "-c",
            "extra.toml",
            "-c",
            "rime/plum:community.toml",
            "tui",
        ])
        .unwrap();
        assert_eq!(解析.附加名錄, ["extra.toml", "rime/plum:community.toml"]);
    }

    #[test]
    fn 本次場地覆蓋加入全局參數並高於_profile() {
        let mut 狀態 = 測試狀態();
        狀態.profile值 = "default".into();
        狀態.配置.profile.insert(
            "default".into(),
            場地配置檔 {
                workspace: Some(PathBuf::from("/profile/ws")),
                download_dir: Some(PathBuf::from("/profile/pkg")),
                frontend: Some("squirrel".into()),
                ..場地配置檔::default()
            },
        );
        let 本次索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == 本次場地命令名)
            .unwrap();
        狀態.切換命令(本次索引);
        for 欄位 in &mut 狀態.參數 {
            match 欄位.名稱 {
                "下載緩存目錄" => 欄位.值 = "/override/pkg".into(),
                "目標前端" => 欄位.值 = "auto".into(),
                _ => {}
            }
        }
        狀態.切換命令(0);

        let 參數 = 狀態.全部參數();
        assert!(參數
            .windows(2)
            .any(|詞| 詞 == ["--download-dir", "/override/pkg"]));
        assert!(參數.windows(2).any(|詞| 詞 == ["--frontend", "auto"]));

        let (_, 場地) = 狀態.解析有效環境().unwrap();
        assert_eq!(場地.下載場地, PathBuf::from("/override/pkg"));
        assert_eq!(場地.前端.as_deref(), Some("auto"));
        assert_eq!(場地.工作區, PathBuf::from("/profile/ws"));
    }

    #[test]
    fn get_命令可指定前端並覆蓋本次場地前端() {
        use structopt::StructOpt;

        let mut 狀態 = 測試狀態();
        let 本次索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == 本次場地命令名)
            .unwrap();
        狀態.切換命令(本次索引);
        for 欄位 in &mut 狀態.參數 {
            if 欄位.名稱 == "目標前端" {
                欄位.值 = "auto".into();
            }
        }
        let get索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "get")
            .unwrap();
        狀態.切換命令(get索引);
        for 欄位 in &mut 狀態.參數 {
            if 欄位.名稱 == "目標前端" {
                欄位.值 = "weasel".into();
            }
        }

        let 參數 = 狀態.全部參數();
        assert_eq!(
            參數.iter().filter(|詞| 詞.as_str() == "--frontend").count(),
            1
        );
        assert!(參數.windows(2).any(|詞| 詞 == ["--frontend", "weasel"]));
        let 解析 =
            crate::命令行參數::from_iter_safe(std::iter::once("rime".to_string()).chain(參數))
                .unwrap();
        assert!(matches!(解析.命令, crate::子命令::Get { .. }));
        assert_eq!(解析.場地.前端.as_deref(), Some("weasel"));
    }

    #[test]
    fn 選單下載選項跟隨表單開關與代理回退() {
        let mut 狀態 = 測試狀態();
        狀態.profile值 = "default".into();
        狀態.終端配置.profile.insert(
            "default".into(),
            下載設定 {
                host: Some("profile.example.com".into()),
                proxy: Some("http://127.0.0.1:7890".into()),
            },
        );
        let 安裝索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "install")
            .unwrap();
        狀態.切換命令(安裝索引);
        for 欄位 in &mut 狀態.參數 {
            match 欄位.旗標 {
                Some("--no-download") => 欄位.值 = "true".into(),
                Some("--host") => 欄位.值 = "cmd.example.com".into(),
                _ => {}
            }
        }
        let 選項 = 狀態.下載執行選項();
        assert!(選項.不下載);
        assert!(!選項.白跑);
        assert_eq!(選項.下載參數.host.as_deref(), Some("cmd.example.com"));
        assert_eq!(
            選項.下載參數.proxy.as_deref(),
            Some("http://127.0.0.1:7890")
        );
    }

    #[test]
    fn 必填參數未填時按_r_攔截並提示() {
        let mut 狀態 = 測試狀態();
        let patch索引 = 狀態
            .命令
            .iter()
            .position(|命令| 命令.名稱 == "patch")
            .unwrap();
        狀態.切換命令(patch索引);
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), false);
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('r'), KeyModifiers::NONE),
            &佈局,
        );
        assert!(!狀態.確認中);
        assert!(狀態.狀態訊息.as_deref().is_some_and(|m| m.contains("配置")));
    }

    #[test]
    fn profile_彈窗可新建切換並刪除配置檔() {
        let 工作區 = std::env::temp_dir().join(format!(
            "rime-tui-profile-modal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&工作區);
        let mut 狀態 = 測試狀態();
        狀態.工作區 = 工作區.clone();
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), false);

        // 打開 Profile 管理彈窗並新建 "work"
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('p'), KeyModifiers::NONE),
            &佈局,
        );
        assert!(狀態.profile彈窗.is_some());
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('n'), KeyModifiers::NONE),
            &佈局,
        );
        for 字 in "work".chars() {
            處理按鍵(
                &mut 狀態,
                按鍵(KeyCode::Char(字), KeyModifiers::NONE),
                &佈局,
            );
        }
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Enter, KeyModifiers::NONE), &佈局);
        assert!(狀態.profile彈窗.is_none());
        assert_eq!(狀態.profile值, "work");
        assert_eq!(狀態.profile選項, vec!["work".to_string()]);

        let (載入配置, _) = settings::載入(&工作區).unwrap();
        assert!(載入配置.profile.contains_key("work"));

        // 再次打開並刪除 "work"
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('p'), KeyModifiers::NONE),
            &佈局,
        );
        處理按鍵(
            &mut 狀態,
            按鍵(KeyCode::Char('d'), KeyModifiers::NONE),
            &佈局,
        );
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Enter, KeyModifiers::NONE), &佈局);
        assert!(狀態.profile彈窗.is_none());
        assert!(狀態.profile選項.is_empty());
        assert_eq!(狀態.profile值, "");

        let (載入配置, _) = settings::載入(&工作區).unwrap();
        assert!(!載入配置.profile.contains_key("work"));
        let _ = std::fs::remove_dir_all(&工作區);
    }

    #[test]
    fn 詳細日誌支援兩級並與靜默模式互斥() {
        let mut 狀態 = 測試狀態();
        狀態.工作區 = std::env::temp_dir().join(format!("rime-tui-verbose-{}", std::process::id()));
        let 設定索引 = 狀態.命令.len() - 1;
        狀態.切換命令(設定索引);
        狀態.焦點 = 焦點::表單;
        狀態.欄位游標 = 狀態
            .參數
            .iter()
            .position(|欄位| 欄位.名稱 == "詳細日誌")
            .unwrap();
        let 佈局 = 計算佈局(Rect::new(0, 0, 120, 40), false);

        // 切換到 -v, 再切換到 -vv
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Right, KeyModifiers::NONE), &佈局);
        assert_eq!(狀態.本次詳細, 1);
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Right, KeyModifiers::NONE), &佈局);
        assert_eq!(狀態.本次詳細, 2);
        assert!(!狀態.本次靜默);
        狀態.切換命令(0);
        let 參數 = 狀態.全部參數();
        assert_eq!(
            參數.iter().filter(|項| 項.as_str() == "--verbose").count(),
            2
        );

        // 開啓靜默模式應自動重置詳細日誌
        狀態.切換命令(設定索引);
        狀態.欄位游標 = 狀態
            .參數
            .iter()
            .position(|欄位| 欄位.名稱 == "靜默模式")
            .unwrap();
        處理按鍵(&mut 狀態, 按鍵(KeyCode::Enter, KeyModifiers::NONE), &佈局);
        assert!(狀態.本次靜默);
        assert_eq!(狀態.本次詳細, 0);
        assert_eq!(狀態.設定文字值("詳細日誌"), "關");
        let _ = std::fs::remove_dir_all(&狀態.工作區);
    }
}
