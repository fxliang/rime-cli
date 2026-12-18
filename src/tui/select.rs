use anyhow::Result;
use console::measure_text_width;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use rime_plum::{
    名錄候選項, 工作區配置, 整理名錄條目, 處方執行選項, 載入工作區名錄, 配方分類
};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

/// 原生配方選擇流程的結果
pub(super) enum 選擇結果 {
    已選(Vec<String>),
    取消,
    無匹配,
}

/// 在 TUI 內打開配方多選器, 選定並填寫參數後返回可拼入命令行的配方詞.
pub(super) fn 選擇配方(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    配置: &工作區配置,
    工作區: &Path,
    下載場地: &Path,
    選項: &處方執行選項,
    動作說明: &str,
    篩選詞: &[String],
) -> Result<選擇結果> {
    if !選項.不下載 && !選項.白跑 && !配置.catalogs.is_empty() {
        terminal.draw(|frame| {
            繪製彈窗(
                frame,
                " 載入配方名錄 ",
                vec![
                    Line::from(Span::styled(
                        "正在同步遠端配方名錄, 請稍候...",
                        Style::default().fg(Color::Yellow),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "若已在表單勾選 --no-download 或 --dry-run, 則僅讀本地緩存.",
                        Style::default().fg(Color::DarkGray),
                    )),
                ],
            );
        })?;
    }
    let 名錄 = 載入工作區名錄(配置, Some(工作區), 下載場地, 選項)?;
    let 候選列表 = 整理名錄條目(&名錄, 篩選詞)?;
    if 候選列表.is_empty() {
        return Ok(選擇結果::無匹配);
    }
    let Some(已選索引) = 多選(terminal, 動作說明, &候選列表)? else {
        return Ok(選擇結果::取消);
    };
    if 已選索引.is_empty() {
        return Ok(選擇結果::取消);
    }
    let mut 詞 = Vec::new();
    for 索引 in 已選索引 {
        let Some(參數表) = 收集參數(terminal, &候選列表[索引])? else {
            return Ok(選擇結果::取消);
        };
        詞.extend(組裝配方詞(&候選列表[索引], &參數表));
    }
    Ok(選擇結果::已選(詞))
}

pub(super) fn 組裝配方詞(
    候選: &名錄候選項, 參數表: &BTreeMap<String, String>
) -> Vec<String> {
    let mut 詞 = vec![候選.調用引用.clone()];
    詞.extend(參數表.iter().map(|(紐, 值)| format!("{紐}={值}")));
    詞
}

fn 可見索引(候選列表: &[名錄候選項], 篩選詞: &str) -> Vec<usize> {
    let 小寫 = 篩選詞.trim().to_lowercase();
    候選列表
        .iter()
        .enumerate()
        .filter(|(_, 項)| 小寫.is_empty() || 項.匹配關鍵字(&小寫))
        .map(|(索引, _)| 索引)
        .collect()
}

fn 視口高度(terminal: &Terminal<CrosstermBackend<io::Stdout>>) -> usize {
    terminal
        .size()
        .map(|尺寸| usize::from(尺寸.height).saturating_sub(4).max(1))
        .unwrap_or(1)
}

fn 讀鍵() -> Result<Option<KeyEvent>> {
    Ok(match event::read()? {
        Event::Key(按鍵) if 按鍵.kind != KeyEventKind::Release => Some(按鍵),
        _ => None,
    })
}

fn 補白(文字: &str, 寬度: usize) -> String {
    let 實寬 = measure_text_width(文字);
    if 實寬 >= 寬度 {
        文字.to_string()
    } else {
        format!("{文字}{}", " ".repeat(寬度 - 實寬))
    }
}

fn 多選(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    動作說明: &str,
    候選列表: &[名錄候選項],
) -> Result<Option<Vec<usize>>> {
    let mut 已選 = vec![false; 候選列表.len()];
    let mut 篩選 = String::new();
    let mut 篩選模式 = false;
    let mut 光標 = 0usize;
    let mut 捲動 = 0usize;

    loop {
        let 可見 = 可見索引(候選列表, &篩選);
        if 可見.is_empty() {
            光標 = 0;
            捲動 = 0;
        } else {
            光標 = 光標.min(可見.len() - 1);
            let 視口 = 視口高度(terminal);
            if 光標 < 捲動 {
                捲動 = 光標;
            } else if 光標 >= 捲動 + 視口 {
                捲動 = 光標 + 1 - 視口;
            }
        }

        terminal.draw(|frame| {
            繪製多選(
                frame,
                &多選視圖 {
                    動作說明,
                    候選列表,
                    已選: &已選,
                    可見: &可見,
                    光標,
                    捲動,
                    篩選: &篩選,
                    篩選模式,
                },
            )
        })?;

        let Some(按鍵) = 讀鍵()? else {
            continue;
        };

        if 篩選模式 {
            match 按鍵.code {
                KeyCode::Enter | KeyCode::Esc => 篩選模式 = false,
                KeyCode::Backspace => {
                    篩選.pop();
                    光標 = 0;
                    捲動 = 0;
                }
                KeyCode::Up if !可見.is_empty() => {
                    光標 = if 光標 == 0 {
                        可見.len() - 1
                    } else {
                        光標 - 1
                    };
                }
                KeyCode::Down if !可見.is_empty() => {
                    光標 = (光標 + 1) % 可見.len();
                }
                KeyCode::Char(c)
                    if !c.is_control() && !按鍵.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    篩選.push(c);
                    光標 = 0;
                    捲動 = 0;
                }
                _ => {}
            }
            continue;
        }

        match 按鍵.code {
            KeyCode::Esc => {
                if 篩選.is_empty() {
                    return Ok(None);
                }
                篩選.clear();
                光標 = 0;
                捲動 = 0;
            }
            KeyCode::Char('q') => return Ok(None),
            KeyCode::Enter => {
                let 結果 = 已選
                    .iter()
                    .enumerate()
                    .filter_map(|(索引, &值)| 值.then_some(索引))
                    .collect();
                return Ok(Some(結果));
            }
            KeyCode::Up | KeyCode::Char('k') if !可見.is_empty() => {
                光標 = if 光標 == 0 {
                    可見.len() - 1
                } else {
                    光標 - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') if !可見.is_empty() => {
                光標 = (光標 + 1) % 可見.len();
            }
            KeyCode::PageUp if !可見.is_empty() => {
                光標 = 光標.saturating_sub(視口高度(terminal));
            }
            KeyCode::PageDown if !可見.is_empty() => {
                光標 = (光標 + 視口高度(terminal)).min(可見.len() - 1);
            }
            KeyCode::Home => 光標 = 0,
            KeyCode::End if !可見.is_empty() => 光標 = 可見.len() - 1,
            KeyCode::Char(' ') if !可見.is_empty() => {
                let 索引 = 可見[光標];
                已選[索引] = !已選[索引];
            }
            KeyCode::Char('a') if !可見.is_empty() => {
                let 全已選 = 可見.iter().all(|&索引| 已選[索引]);
                for &索引 in &可見 {
                    已選[索引] = !全已選;
                }
            }
            KeyCode::Char('/') => 篩選模式 = true,
            KeyCode::Backspace if !篩選.is_empty() => {
                篩選.pop();
                光標 = 0;
                捲動 = 0;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct 多選視圖<'a> {
    動作說明: &'a str,
    候選列表: &'a [名錄候選項],
    已選: &'a [bool],
    可見: &'a [usize],
    光標: usize,
    捲動: usize,
    篩選: &'a str,
    篩選模式: bool,
}

fn 繪製多選(frame: &mut Frame, 視圖: &多選視圖<'_>) {
    let 多選視圖 {
        動作說明,
        候選列表,
        已選,
        可見,
        光標,
        捲動,
        篩選,
        篩選模式,
    } = *視圖;
    let 區域 = frame.area();
    frame.render_widget(Clear, 區域);
    let 標題 = format!(
        " 選擇要{動作說明}的配方  ({} / {}) ",
        可見.len(),
        候選列表.len()
    );
    let 區塊 = Block::default()
        .title(標題)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::LightCyan));
    let 內 = 區塊.inner(區域);
    frame.render_widget(區塊, 區域);

    let 佈局 = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(內);

    let 篩選行 = if 篩選模式 {
        format!("篩選: {篩選}_  (輸入即時過濾, 回車/Esc 返回)")
    } else if 篩選.is_empty() {
        "操作: ↑/↓ 移動  Space 勾選  a 全選  / 篩選  Enter 確認  Esc 取消".to_string()
    } else {
        format!("篩選: {篩選}  (↑/↓ 移動, Space 勾選, / 修改, Esc 清空, Enter 確認)")
    };
    frame.render_widget(
        Paragraph::new(篩選行).style(Style::default().fg(Color::Gray)),
        佈局[0],
    );

    let 引用寬 = 候選列表
        .iter()
        .map(|項| measure_text_width(&項.調用引用))
        .max()
        .unwrap_or(10)
        .clamp(10, 22);
    let 名稱寬 = 候選列表
        .iter()
        .map(|項| measure_text_width(項.中文名()))
        .max()
        .unwrap_or(10)
        .clamp(10, 20);

    let 視口 = usize::from(佈局[1].height);
    let mut 行 = Vec::with_capacity(視口);
    if 可見.is_empty() {
        行.push(Line::from(Span::styled(
            "  (沒有符合條件的配方)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let 起 = 捲動.min(可見.len());
        let 止 = (捲動 + 視口).min(可見.len());
        for (相對, &索引) in 可見[起..止].iter().enumerate() {
            let 是游標 = 起 + 相對 == 光標;
            let 項 = &候選列表[索引];
            let 游標符 = if 是游標 { ">" } else { " " };
            let 勾選符 = if 已選[索引] { "[x]" } else { "[ ]" };
            let 引用列 = 補白(&項.調用引用, 引用寬);
            let 名稱列 = 補白(項.中文名(), 名稱寬);
            let mut 徽章 = String::new();
            if 項.分類 == 配方分類::配方集 {
                徽章.push_str(" [集合]");
            }
            if !項.預填參數.is_empty() {
                徽章.push_str(&format!(" [已填: {}]", 項.預填摘要()));
            }
            if 項.仍有待填參數() {
                徽章.push_str(" [需參數]");
            }
            let 行樣式 = if 是游標 {
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let 勾選樣式 = if 已選[索引] {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            行.push(Line::from(vec![
                Span::styled(format!(" {游標符} "), 行樣式),
                Span::styled(勾選符, 勾選樣式),
                Span::styled(format!(" {引用列}  "), 行樣式),
                Span::styled(format!("{名稱列}  "), 行樣式),
                Span::styled(徽章, Style::default().fg(Color::Yellow)),
                Span::styled(
                    format!(" {}", 項.簡短摘要()),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(Text::from(行)), 佈局[1]);

    let 已選數 = 已選.iter().filter(|值| **值).count();
    frame.render_widget(
        Paragraph::new(format!(" 已選 {已選數} 項")).style(Style::default().fg(Color::Gray)),
        佈局[2],
    );
}

fn 收集參數(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    候選: &名錄候選項,
) -> Result<Option<BTreeMap<String, String>>> {
    let mut 參數表 = 候選.預填參數.clone();
    for (紐, 定義) in &候選.條目.params {
        if 參數表.contains_key(紐) {
            continue;
        }
        let 標題 = format!("{} · {}", 候選.調用引用, 紐);
        let 描述 = 定義.description.as_deref().unwrap_or("");
        if !定義.values.is_empty() {
            match 單選(terminal, &標題, 描述, &定義.values, 定義.default.as_deref())? {
                Some(值) => {
                    參數表.insert(紐.clone(), 值);
                }
                None => return Ok(None),
            }
        } else {
            match 輸入(
                terminal,
                &標題,
                描述,
                定義.default.as_deref(),
                定義.required,
            )? {
                Some(Some(值)) => {
                    參數表.insert(紐.clone(), 值);
                }
                Some(None) => {}
                None => return Ok(None),
            }
        }
    }
    Ok(Some(參數表))
}

fn 單選(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    標題: &str,
    描述: &str,
    可選值: &[String],
    默認值: Option<&str>,
) -> Result<Option<String>> {
    if 可選值.is_empty() {
        return Ok(Some(默認值.unwrap_or_default().to_string()));
    }
    let mut 光標 = 默認值
        .and_then(|默認| 可選值.iter().position(|值| 值 == 默認))
        .unwrap_or(0);
    loop {
        terminal.draw(|frame| 繪製單選(frame, 標題, 描述, 可選值, 光標))?;
        let Some(按鍵) = 讀鍵()? else {
            continue;
        };
        match 按鍵.code {
            KeyCode::Up | KeyCode::Char('k') => {
                光標 = if 光標 == 0 {
                    可選值.len() - 1
                } else {
                    光標 - 1
                };
            }
            KeyCode::Down | KeyCode::Char('j') => 光標 = (光標 + 1) % 可選值.len(),
            KeyCode::Home => 光標 = 0,
            KeyCode::End => 光標 = 可選值.len() - 1,
            KeyCode::Enter => return Ok(Some(可選值[光標].clone())),
            KeyCode::Esc | KeyCode::Char('q') => return Ok(None),
            _ => {}
        }
    }
}

fn 繪製單選(
    frame: &mut Frame, 標題: &str, 描述: &str, 可選值: &[String], 光標: usize
) {
    let mut 行 = vec![Line::from(Span::styled(
        標題,
        Style::default()
            .fg(Color::LightGreen)
            .add_modifier(Modifier::BOLD),
    ))];
    if !描述.is_empty() {
        行.push(Line::from(Span::styled(
            描述,
            Style::default().fg(Color::DarkGray),
        )));
    }
    行.push(Line::from(""));
    for (索引, 值) in 可選值.iter().enumerate() {
        let 是游標 = 索引 == 光標;
        let 樣式 = if 是游標 {
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        行.push(Line::from(Span::styled(
            format!("  {} {值}", if 是游標 { ">" } else { " " }),
            樣式,
        )));
    }
    行.push(Line::from(""));
    行.push(Line::from(Span::styled(
        "↑/↓ 選擇  Enter 確認  Esc 取消",
        Style::default().fg(Color::Gray),
    )));
    繪製彈窗(frame, " 選擇參數值 ", 行);
}

fn 輸入(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    標題: &str,
    描述: &str,
    默認值: Option<&str>,
    必填: bool,
) -> Result<Option<Option<String>>> {
    let mut 緩衝 = String::new();
    let mut 錯誤: Option<&str> = None;
    loop {
        terminal.draw(|frame| 繪製輸入(frame, 標題, 描述, 默認值, 必填, &緩衝, 錯誤))?;
        let Some(按鍵) = 讀鍵()? else {
            continue;
        };
        match 按鍵.code {
            KeyCode::Enter => {
                let 值 = 緩衝.trim();
                if !值.is_empty() {
                    return Ok(Some(Some(值.to_string())));
                }
                if let Some(默認) = 默認值 {
                    return Ok(Some(Some(默認.to_string())));
                }
                if 必填 {
                    錯誤 = Some("此參數爲必填項, 請輸入有效值");
                    continue;
                }
                return Ok(Some(None));
            }
            KeyCode::Esc => return Ok(None),
            KeyCode::Backspace => {
                緩衝.pop();
                錯誤 = None;
            }
            KeyCode::Char(字)
                if !字.is_control() && !按鍵.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                緩衝.push(字);
                錯誤 = None;
            }
            _ => {}
        }
    }
}

fn 繪製輸入(
    frame: &mut Frame,
    標題: &str,
    描述: &str,
    默認值: Option<&str>,
    必填: bool,
    緩衝: &str,
    錯誤: Option<&str>,
) {
    let mut 行 = vec![Line::from(Span::styled(
        標題,
        Style::default()
            .fg(Color::LightGreen)
            .add_modifier(Modifier::BOLD),
    ))];
    if !描述.is_empty() {
        行.push(Line::from(Span::styled(
            描述,
            Style::default().fg(Color::DarkGray),
        )));
    }
    let 提示 = if let Some(默認) = 默認值 {
        format!("默認: {默認}")
    } else if 必填 {
        "必填".to_string()
    } else {
        "可選, 留空跳過".to_string()
    };
    行.push(Line::from(Span::styled(
        提示,
        Style::default().fg(Color::DarkGray),
    )));
    行.push(Line::from(""));
    行.push(Line::from(Span::styled(
        format!("> {緩衝}_"),
        Style::default()
            .fg(Color::LightGreen)
            .add_modifier(Modifier::BOLD),
    )));
    if let Some(錯誤) = 錯誤 {
        行.push(Line::from(Span::styled(
            錯誤,
            Style::default().fg(Color::Red),
        )));
    }
    行.push(Line::from(""));
    行.push(Line::from(Span::styled(
        "Enter 確認  Esc 取消",
        Style::default().fg(Color::Gray),
    )));
    繪製彈窗(frame, " 填寫配方參數 ", 行);
}

fn 繪製彈窗(frame: &mut Frame, 標題: &str, 行: Vec<Line<'_>>) {
    let 區域 = frame.area();
    frame.render_widget(Clear, 區域);
    let 區塊 = Block::default()
        .title(標題)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::LightCyan));
    let 內 = 區塊.inner(區域);
    frame.render_widget(區塊, 區域);
    frame.render_widget(
        Paragraph::new(Text::from(行)).wrap(Wrap { trim: false }),
        內,
    );
}

#[cfg(test)]
mod 測試 {
    use super::*;
    use rime_plum::配方名錄;

    #[test]
    fn 篩選保留名錄順序且空篩選返回全部() {
        let 名錄 = 配方名錄::內置默認();
        let 候選 = 整理名錄條目(&名錄, &[]).unwrap();
        let 可見 = 可見索引(&候選, "");
        assert_eq!(可見, (0..候選.len()).collect::<Vec<_>>());
        let 過濾 = 可見索引(&候選, "octagram");
        assert!(!過濾.is_empty());
        assert!(過濾.iter().all(|&索引| 候選[索引].匹配關鍵字("octagram")));
        assert!(可見索引(&候選, "no-such-recipe").is_empty());
    }

    #[test]
    fn 組裝配方詞附帶預填與補充參數() {
        let 名錄 = 配方名錄::內置默認();
        let 候選 = 整理名錄條目(
            &名錄,
            &[":octagram".to_string(), "schema=luna_pinyin".to_string()],
        )
        .unwrap();
        let 項 = 候選.iter().find(|項| 項.調用引用 == ":octagram").unwrap();
        let mut 參數表 = 項.預填參數.clone();
        參數表.insert("variant".into(), "hans".into());
        let 詞 = 組裝配方詞(項, &參數表);
        assert_eq!(詞[0], ":octagram");
        assert!(詞.contains(&"schema=luna_pinyin".to_string()));
        assert!(詞.contains(&"variant=hans".to_string()));

        let 全部 = 整理名錄條目(&名錄, &[]).unwrap();
        let 包 = 全部.iter().find(|項| 項.調用引用 == "prelude").unwrap();
        assert_eq!(
            組裝配方詞(包, &BTreeMap::new()),
            vec!["prelude".to_string()]
        );
    }
}
