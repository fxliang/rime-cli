use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui::Frame;
use rime_plum::場地配置檔;

use super::{settings, 居中固定, 狀態};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Profile彈窗 {
    列表 {
        光標: usize,
    },
    新建 {
        名稱: String,
        錯誤: Option<String>,
    },
    刪除確認 {
        名稱: String,
    },
}

pub(super) fn 打開彈窗(狀態: &mut 狀態) {
    let 光標 = if 狀態.profile選項.is_empty() {
        0
    } else {
        狀態.profile游標.min(狀態.profile選項.len() - 1)
    };
    狀態.profile彈窗 = Some(Profile彈窗::列表 { 光標 });
}

pub(super) fn 處理按鍵(狀態: &mut 狀態, 按鍵: KeyEvent) {
    let Some(mut 彈窗) = 狀態.profile彈窗.take() else {
        return;
    };
    match &mut 彈窗 {
        Profile彈窗::列表 { 光標 } => {
            let 總數 = 狀態.profile選項.len();
            if 總數 > 0 {
                *光標 = (*光標).min(總數 - 1);
            } else {
                *光標 = 0;
            }
            match 按鍵.code {
                KeyCode::Esc | KeyCode::Char('q') => return,
                KeyCode::Up | KeyCode::Char('k') if 總數 > 0 => {
                    *光標 = if *光標 == 0 {
                        總數 - 1
                    } else {
                        *光標 - 1
                    };
                }
                KeyCode::Down | KeyCode::Char('j') if 總數 > 0 => {
                    *光標 = (*光標 + 1) % 總數;
                }
                KeyCode::Enter if 總數 > 0 => {
                    let 名稱 = 狀態.profile選項[*光標].clone();
                    狀態.profile游標 = *光標;
                    狀態.profile值 = 名稱.clone();
                    狀態.重建設定欄位();
                    狀態.狀態訊息 = Some(format!("已切換 profile: {名稱}"));
                    return;
                }
                KeyCode::Char('n') => {
                    狀態.profile彈窗 = Some(Profile彈窗::新建 {
                        名稱: String::new(),
                        錯誤: None,
                    });
                    return;
                }
                KeyCode::Char('d') if 總數 > 0 => {
                    let 名稱 = 狀態.profile選項[*光標].clone();
                    狀態.profile彈窗 = Some(Profile彈窗::刪除確認 { 名稱 });
                    return;
                }
                _ => {}
            }
            狀態.profile彈窗 = Some(彈窗);
        }
        Profile彈窗::新建 { 名稱, 錯誤 } => match 按鍵.code {
            KeyCode::Esc => {
                打開彈窗(狀態);
            }
            KeyCode::Backspace => {
                名稱.pop();
                *錯誤 = None;
                狀態.profile彈窗 = Some(彈窗);
            }
            KeyCode::Char(字)
                if !字.is_control() && !按鍵.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                名稱.push(字);
                *錯誤 = None;
                狀態.profile彈窗 = Some(彈窗);
            }
            KeyCode::Enter => {
                let 新名稱 = 名稱.trim().to_string();
                if 新名稱.is_empty() {
                    *錯誤 = Some("請輸入 profile 名稱".into());
                    狀態.profile彈窗 = Some(彈窗);
                    return;
                }
                if 狀態.配置.profile.contains_key(&新名稱) {
                    *錯誤 = Some(format!("profile [{新名稱}] 已存在"));
                    狀態.profile彈窗 = Some(彈窗);
                    return;
                }
                let mut 配置 = 狀態.配置.clone();
                配置.profile.insert(新名稱.clone(), 場地配置檔::default());
                match settings::保存(&狀態.工作區, &配置, &狀態.終端配置) {
                    Ok(()) => {
                        狀態.配置 = 配置;
                        狀態.profile選項 = 狀態.配置.profile.keys().cloned().collect();
                        狀態.profile值 = 新名稱.clone();
                        狀態.profile游標 = 狀態
                            .profile選項
                            .iter()
                            .position(|項| 項 == &新名稱)
                            .unwrap_or(0);
                        狀態.重建設定欄位();
                        狀態.狀態訊息 = Some(format!("已新建並切換 profile: {新名稱}"));
                    }
                    Err(e) => {
                        *錯誤 = Some(format!("保存失敗: {e:#}"));
                        狀態.profile彈窗 = Some(彈窗);
                    }
                }
            }
            _ => {
                狀態.profile彈窗 = Some(彈窗);
            }
        },
        Profile彈窗::刪除確認 { 名稱 } => match 按鍵.code {
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {
                打開彈窗(狀態);
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                let 目標 = 名稱.clone();
                let mut 配置 = 狀態.配置.clone();
                let mut 終端配置 = 狀態.終端配置.clone();
                配置.profile.shift_remove(&目標);
                終端配置.profile.remove(&目標);
                match settings::保存(&狀態.工作區, &配置, &終端配置) {
                    Ok(()) => {
                        狀態.配置 = 配置;
                        狀態.終端配置 = 終端配置;
                        狀態.profile選項 = 狀態.配置.profile.keys().cloned().collect();
                        if 狀態.profile值 == 目標 {
                            狀態.profile值 = if 狀態.配置.profile.contains_key("default") {
                                "default".into()
                            } else {
                                狀態.profile選項.first().cloned().unwrap_or_default()
                            };
                        }
                        狀態.profile游標 = 狀態
                            .profile選項
                            .iter()
                            .position(|項| 項 == &狀態.profile值)
                            .unwrap_or(0);
                        狀態.重建設定欄位();
                        狀態.狀態訊息 = Some(format!("已刪除 profile: {目標}"));
                    }
                    Err(e) => {
                        狀態.狀態訊息 = Some(format!("刪除 profile 失敗: {e:#}"));
                    }
                }
            }
            _ => {
                狀態.profile彈窗 = Some(彈窗);
            }
        },
    }
}

pub(super) fn 繪製彈窗(frame: &mut Frame, 狀態: &狀態, 彈窗狀態: &Profile彈窗) {
    let mut 行: Vec<Line<'static>> = Vec::new();
    let 標題 = match 彈窗狀態 {
        Profile彈窗::列表 { 光標 } => {
            行.push(Line::from(Span::styled(
                "選擇或管理配置檔 (config.toml / tui.toml)",
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            )));
            行.push(Line::from(""));
            if 狀態.profile選項.is_empty() {
                行.push(Line::from(Span::styled(
                    "  (尚無 profile，請按 n 新建)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                for (索引, 名稱) in 狀態.profile選項.iter().enumerate() {
                    let 選中 = 索引 == (*光標).min(狀態.profile選項.len() - 1);
                    let 當前標記 = if 名稱 == &狀態.profile值 {
                        "  (當前)"
                    } else {
                        ""
                    };
                    let 樣式 = if 選中 {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    行.push(Line::from(vec![
                        Span::styled(if 選中 { " > " } else { "   " }, 樣式),
                        Span::styled(format!("{名稱}{當前標記}"), 樣式),
                    ]));
                }
            }
            行.push(Line::from(""));
            行.push(Line::from(Span::styled(
                "↑/↓ 移動  Enter 切換  n 新建  d 刪除  Esc 取消",
                Style::default().fg(Color::Gray),
            )));
            " Profile 管理 "
        }
        Profile彈窗::新建 { 名稱, 錯誤 } => {
            行.push(Line::from(Span::styled(
                "新建 profile",
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            )));
            行.push(Line::from(""));
            行.push(Line::from(Span::styled(
                format!("> {名稱}▏"),
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            )));
            if let Some(ref msg) = 錯誤 {
                行.push(Line::from(Span::styled(
                    msg.clone(),
                    Style::default().fg(Color::Red),
                )));
            }
            行.push(Line::from(""));
            行.push(Line::from(Span::styled(
                "Enter 創建並切換  Esc 返回列表",
                Style::default().fg(Color::Gray),
            )));
            " 新建 Profile "
        }
        Profile彈窗::刪除確認 { 名稱 } => {
            行.push(Line::from(Span::styled(
                format!("確定刪除 profile [{名稱}]?"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            行.push(Line::from(""));
            行.push(Line::from("將從 config.toml 與 tui.toml 中移除此配置檔."));
            行.push(Line::from(""));
            行.push(Line::from(Span::styled(
                "Enter / y 確認刪除    Esc / n 返回",
                Style::default().fg(Color::Gray),
            )));
            " 刪除 Profile "
        }
    };

    let 區域: Rect = 居中固定(frame.area(), 62, (行.len() as u16 + 4).max(8));
    frame.render_widget(Clear, 區域);
    let 元件 = Paragraph::new(Text::from(行))
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .title(標題)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightCyan))
                .padding(Padding::uniform(1)),
        );
    frame.render_widget(元件, 區域);
}
