# rime-cli

Rime 輸入法配方管理器與數據構建工具, 集成 `librime` 編譯, 補丁與測試能力, 幫助輸入方案作者與用家以配方爲單位創作, 分發, 離線構建並安全部署 Rime 配置.

本倉庫以 Cargo Workspace 提供純庫包 (`rime-plum`, 位於 [crates/rime-plum](crates/rime-plum)) 與命令行包 (`rime-cli`, 二進制名 `rime`), 可作爲圖形配置程序或 CI 流水線的後端, 並與未來的 `rime` 核心引擎庫無衝突並存. 完整架構設計與工作區管線詳見 [DESIGN.md](DESIGN.md); `recipe.toml`, `catalog.toml`, `config.toml` 等 TOML 文件格式與選項詳見 [docs/formats.md](docs/formats.md).

## 安裝

無需 Rust 工具鏈, 可直接通過 [rime/plum](https://github.com/rime/plum) 一鍵腳本從 GitHub Releases 下載最新預編譯版本至 `~/.rime/bin`:

```bash
# macOS / Linux
curl -fsSL https://raw.githubusercontent.com/rime/plum/master/rime-install | bash
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/rime/plum/master/rime-install.ps1 | iex
```

亦可前往 [Releases](https://github.com/lotem/rime-cli/releases/latest) 手動下載對應平台的壓縮包 (Linux `tar.gz`, macOS `tar.gz`, Windows `zip` / `7z`).

## 快速上手

### 1. 檢視環境與可用配方名錄

```bash
# 查看默認工作區 (~/.rime), 四個場地路徑與自動探測到的本地前端
rime env

# 列出當前工作區生效名錄中的全部配方 (按 TOML 源文件定義順序展示)
rime list

# 按關鍵字或元配方集過濾, 或加 -l 查看完整倉庫名片, 依賴與參數明細
rime list pinyin
rime list :preset
rime list -l :octagram luna-pinyin
```

### 2. 交互式選單安裝

```bash
# 打開終端方向鍵多選菜單 (支持空格勾選, / 即時篩選, 帶參配方自動引導填參)
rime install --select

# 先以 --dry-run (白跑) 預覽展開計劃, 或直接 --deploy 一鍵安裝 + 構建 + 測試 + 部署
rime install -s --dry-run :preset
rime install -s --deploy
```

### 3. 可選交互式命令界面

TUI 是非默認 Cargo feature, 編譯時選擇啓用; 全屏界面以分欄命令清單與具名表單呈現參數, 開關和有限選項可直接切換. 執行確認有內邊距, 命令輸出收集在界面日誌面板中; 執行結束後可返回表單繼續操作或退出:

```bash
cargo build --features tui
./target/debug/rime tui
```

輸出面板保留最近 5000 行終端歷史, 包含 ANSI 着色與進度條. 滾輪事件按滑鼠所在區域分發: 命令清單切換命令, 參數表單切換欄位, 輸出面板查看歷史; 滾動或點擊面板也會把焦點移到該區域, 也可按 `Tab` / `Shift+Tab` 循環焦點. `PageUp` / `PageDown` 作用於當前焦點區域; 任意焦點下可用 `Ctrl+PageUp` / `Ctrl+PageDown` 直接回看輸出, 或按 `l` 把焦點移到日誌. `Ctrl+Home` 跳至最舊輸出, `Ctrl+End` 返回最新輸出並繼續自動跟隨. 執行期間可直接在輸出面板上滾輪回看, `PageUp` / `PageDown` 亦保留給輸出面板; 其餘按鍵轉發給子命令.

`install` / `download` 表單勾選「使用配方選單」後, 執行時會在界面內打開原生配方多選器: 支持關鍵字篩選, 空格勾選與 `a` 全選, 選定後逐項填寫參數 (可選值列表或文字輸入), 再直接組裝命令參數執行. 名錄同步跟隨表單的 `--no-download` / `--dry-run` 與下載選項; 未勾選「使用配方選單」時仍沿用表單中的配方引用. 命令清單中的 `本次場地` 可為當前會話臨時覆蓋 `--workspace`, 四場地, `--frontend` 與臨時附加配方名錄 (`--catalog`, 多項以空格分隔, 亦可啓動時以 `rime -c <名錄> tui` 傳入). 名錄維護命令 `catalog add` / `catalog sync` 同樣可在清單中操作, 支持填寫目標 `catalog.toml`, `--id` / `--name`, `--no-download`, `--dry-run` 與 `--check`.

命令清單末尾的 `設定` 分區集中管理當前 profile 的工作區, 四場地目錄, 目標前端, 倉庫域名與代理地址. 文字欄位按 Enter 提交, 或切換開關/選項時會即時保存; 也可按 `s` 或 `Ctrl+S` 手動保存, 按 `p` 打開 Profile 管理彈窗 (切換, 新建或刪除 profile). 場地與前端寫入 `<工作區>/config.toml` 的 `[profile.<name>]`, 供命令行與 TUI 共用. 倉庫域名與代理地址寫入 `<工作區>/tui.toml` 的同名 profile, 由 TUI 在執行 `download` / `get` / `install` / `catalog add` / `catalog sync` 時轉爲 `--host` / `--proxy` 參數; 命令表單留空時沿用公共設定, 填寫時僅覆蓋本次運行. 普通命令的下載設定由命令參數提供. TUI 啓動時會自動將舊 `config.toml` 中的 `host` / `proxy` 遷移到 `tui.toml`; 已有舊配置的用家需先啓動一次 TUI 完成遷移.

靜默模式與詳細日誌只是本次運行選項, 不會寫入配置; `--token` 也只在單次命令中提供, 不落盤.

### 4. 命令行直接安裝與傳參

```bash
# 安裝預設基礎配方集, 並一鍵構建, 測試與部署到自動探測的本地前端
rime install :preset --deploy --frontend auto

# 帶參數安裝 (參數以空格分隔緊跟在配方之後, 一條命令可同時裝多個配方)
rime install prelude luna-pinyin :octagram schema=luna_pinyin variant=hans

# 僅預覽執行計劃, 不改動工作區文件
rime install --dry-run :octagram schema=luna_pinyin variant=hans

# 安裝遠端倉庫及其子目錄子配方
rime install iDvel/rime-ice:others/recipes/full
```

### 5. 新建, 管理與分享配方倉庫

使用 `rime new` 快速生成起步 `recipe.toml` (空目錄或指定名稱生成個人配置模板; 已有 `*.schema.yaml` 的目錄自動生成方案倉庫模板, 既有文件絕不覆蓋):

```bash
# 新建個人配置目錄並生成起步 recipe.toml
rime new my-rime

# 在既有輸入方案倉庫根目錄下自動識別 *.schema.yaml 並生成方案倉庫模板
cd rime-wubi && rime new
```

將可分享的配方寫在個人倉庫的 `recipe.toml` 中 (禁止寫入本機路徑或 `[profile.*]`):

```toml
[recipe]
id = "my-rime"
name = "我的主力配置"
dependencies = [
  "prelude",
  "luna-pinyin",
  { recipe = ":octagram", params = { schema = "luna_pinyin", variant = "hant" } },
]

steps = [
  { add = ["luna_pinyin"] },
  { patch = { config = "default", key = "menu/page_size", value = "9" } },
  # { select = "luna_pinyin" },
]
```

本機前端與路徑偏好獨立保存在 `~/.rime/config.toml` (不隨配方分享; 默認離線使用內置名錄, 如需疊加遠端名錄倉庫可配置 `catalogs`):

```toml
# 可選: 疊加遠端配方名錄倉庫
# catalogs = ["rime/plum"]

[profile.default]
frontend = "auto"

[profile.emacs-rime]
frontend = "emacs-rime"
target_dir = "~/.config/emacs-rime"
```

一鍵安裝並部署:

```bash
# 本機開發目錄一鍵執行 (自動讀取當前目錄 recipe.toml)
cd my-rime && rime install --deploy

# 換機或分享給他人時直接從遠端倉庫安裝
rime install alice/my-rime --deploy

# 指定本機配置檔
rime --profile emacs-rime install --deploy
```

### 6. 常用原子子命令

`rime` 亦支持分步執行四場地管線 (`pkg/` -> `src/` -> `stage/` -> `target/`):

```bash
rime download :preset
rime install --no-download :preset
rime add luna_pinyin
rime patch default menu/page_size 9
rime build
rime test luna_pinyin
rime deploy --frontend auto
rime select luna_pinyin --frontend auto  # 就地更新目標目錄 user.yaml
```

## 開發構建與測試

推薦使用 `cargo-make` (詳見 [Makefile.toml](Makefile.toml)), 會自動注入各平台的 `librime` 路徑與編譯選項:

```bash
cargo make pre-build        # 下載或安裝對應平台的 librime 依賴
cargo make build            # 構建工作區 (rime-plum 與 rime-cli)
cargo make test             # 單線程運行全部單元測試 (避免 librime 單例競態)
cargo make clippy           # 嚴格靜態檢查 (-D warnings)
cargo make run list         # 運行 rime 命令行工具
cargo make package-release  # 打包當前平台發佈歸檔 (Linux/macOS tar.gz, Windows zip 與 7z)
```

在 Termux (Android) 上構建時, 默認特性 `vendored-openssl` 會嘗試靜態編譯 OpenSSL 且未必可用. 可改用 `termux` 特性, 通過系統 OpenSSL 並關閉默認特性:

```bash
cargo make build-termux     # 等價於 cargo build --no-default-features --features tui,termux
cargo make test-termux      # 單線程測試
cargo make clippy-termux    # 嚴格靜態檢查
cargo make run-termux list  # 運行命令行工具
```

即 Termux 上 `vendored-openssl` 不參與構建, 其餘平臺仍默認開啓. 注意 feature 只增不減, 故必須以 `--no-default-features` 搭配 `termux` 使用, 單獨 `--features termux` 不會關閉默認的 `vendored-openssl`.

若僅驗證純 Rust 庫 `rime-plum` (不依賴 C++ `librime`), 可關閉默認特性運行:

```bash
cargo test -p rime-plum --no-default-features -- --test-threads=1
RUSTDOCFLAGS="-D warnings" cargo doc -p rime-plum --no-default-features --no-deps
```

若不使用 `cargo-make`, macOS / Windows 手動執行 `cargo` 時需自行設置 `LIBRIME_INCLUDE_DIR="${PWD}/librime/dist/include"` 與 `LIBRIME_LIB_DIR="${PWD}/librime/dist/lib"` (macOS 另需 `RUSTFLAGS="-C link-arg=-Wl,-rpath,@executable_path"`; 直接運行 `./target/debug/rime` 需設置 `DYLD_FALLBACK_LIBRARY_PATH="${PWD}/librime/dist/lib"`). Linux 預編譯二進制動態鏈接系統 `librime`, 運行前請安裝 `librime1` (Debian/Ubuntu) 或對應發行版軟件包.
