use anyhow::Context;
use rime_plum::工作區配置;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

/// TUI 公共下載設定, 由界面轉爲命令參數.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct 下載設定 {
    pub host: Option<String>,
    pub proxy: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct 終端配置 {
    #[serde(default)]
    pub profile: BTreeMap<String, 下載設定>,
}

fn 寫入配置(路徑: &Path, 文本: &str) -> anyhow::Result<()> {
    let 目錄 = 路徑.parent().context("配置文件缺少父目錄")?;
    fs::create_dir_all(目錄).with_context(|| format!("無法創建配置目錄: {}", 目錄.display()))?;
    let mut 臨時 = tempfile::NamedTempFile::new_in(目錄).context("無法創建臨時配置文件")?;
    臨時
        .write_all(文本.as_bytes())
        .context("無法寫入臨時配置文件")?;
    臨時
        .persist(路徑)
        .with_context(|| format!("無法替換配置文件: {}", 路徑.display()))?;
    Ok(())
}

pub(super) fn 保存(
    工作區: &Path, 配置: &工作區配置, 終端: &終端配置
) -> anyhow::Result<()> {
    let 配置文本 = toml::to_string_pretty(配置).context("序列化工作區配置失敗")?;
    let 終端文本 = toml::to_string_pretty(終端).context("序列化 TUI 配置失敗")?;
    // 先保存下載設定, 遷移舊配置時才不會在清理原字段後丟失設定.
    寫入配置(&工作區.join("tui.toml"), &終端文本)?;
    寫入配置(&工作區.join("config.toml"), &配置文本)
}

pub(super) fn 載入(工作區: &Path) -> anyhow::Result<(工作區配置, 終端配置)> {
    let 終端路徑 = 工作區.join("tui.toml");
    let mut 終端: 終端配置 = if 終端路徑.is_file() {
        let 文本 = fs::read_to_string(&終端路徑).context("無法讀取 TUI 配置")?;
        toml::from_str(&文本).context("解析 TUI 配置失敗")?
    } else {
        終端配置::default()
    };
    let 配置路徑 = 工作區.join("config.toml");
    if !配置路徑.is_file() {
        return Ok((工作區配置::default(), 終端));
    }
    let 文本 = fs::read_to_string(&配置路徑).context("無法讀取工作區配置")?;
    let mut 原文: toml::Value = toml::from_str(&文本).context("解析工作區配置失敗")?;
    let mut 需遷移 = false;
    if let Some(profiles) = 原文.get_mut("profile").and_then(toml::Value::as_table_mut) {
        for (名稱, profile) in profiles {
            let Some(字段) = profile.as_table_mut() else {
                continue;
            };
            let mut 舊設定 = toml::Table::new();
            for 紐 in ["host", "proxy"] {
                if let Some(值) = 字段.remove(紐) {
                    舊設定.insert(紐.into(), 值);
                }
            }
            if !舊設定.is_empty() {
                let 下載 = toml::Value::Table(舊設定)
                    .try_into()
                    .with_context(|| format!("解析 profile [{}] 的舊下載設定失敗", 名稱))?;
                終端.profile.entry(名稱.clone()).or_insert(下載);
                需遷移 = true;
            }
        }
    }
    let 配置 = 原文.try_into().context("解析工作區配置失敗")?;
    if 需遷移 {
        保存(工作區, &配置, &終端)?;
    }
    Ok((配置, 終端))
}

#[cfg(test)]
mod 測試 {
    use super::*;

    #[test]
    fn 遷移舊下載設定並保留名錄與全部場地配置() {
        let 工作區 = tempfile::tempdir().unwrap();
        fs::write(
            工作區.path().join("config.toml"),
            r#"
catalogs = ["rime/rime-recipes"]
[profile.default]
workspace = "/tmp/rime-ws"
host = "old.example.com"
proxy = "http://127.0.0.1:7890"
[profile.editor]
target_dir = "/tmp/editor"
host = "editor.example.com"
proxy = "http://127.0.0.1:7890"
"#,
        )
        .unwrap();
        // 新配置已有的同名設定優先, 支持遷移中斷後重試.
        fs::write(
            工作區.path().join("tui.toml"),
            r#"
[profile.default]
host = "new.example.com"
"#,
        )
        .unwrap();
        let (配置, 終端) = 載入(工作區.path()).unwrap();
        assert_eq!(配置.catalogs, ["rime/rime-recipes"]);
        assert_eq!(
            配置.profile["default"].workspace.as_deref(),
            Some(Path::new("/tmp/rime-ws"))
        );
        assert_eq!(
            配置.profile["editor"].target_dir.as_deref(),
            Some(Path::new("/tmp/editor"))
        );
        assert_eq!(
            終端.profile["default"].host.as_deref(),
            Some("new.example.com")
        );
        assert_eq!(
            終端.profile["editor"].host.as_deref(),
            Some("editor.example.com")
        );
        assert_eq!(
            終端.profile["editor"].proxy.as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(工作區配置::從工作區載入(工作區.path()).unwrap(), 配置);
        assert_eq!(載入(工作區.path()).unwrap(), (配置, 終端));
    }

    #[test]
    fn 無效舊配置不改寫任何文件() {
        for 原文 in [
            "[profile.default]\nhost = 42\n",
            "[profile.default]\nhost = 'example.com'\nunknown = true\n",
        ] {
            let 工作區 = tempfile::tempdir().unwrap();
            let 路徑 = 工作區.path().join("config.toml");
            fs::write(&路徑, 原文).unwrap();
            assert!(載入(工作區.path()).is_err());
            assert_eq!(fs::read_to_string(路徑).unwrap(), 原文);
            assert!(!工作區.path().join("tui.toml").exists());
        }
    }
}
