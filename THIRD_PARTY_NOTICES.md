# 第三方代码与资源

## 花笺 Floral Notepaper

本项目重写自 Achilng 的 [Floral Notepaper](https://github.com/Achilng/floral-notepaper/tree/f74c720a59d986b0c83abb9286a07a54e2faae7a)。以下内容沿用上游的 [MIT 许可及版权声明](LICENSE.upstream)。

| 本项目文件 | 上游来源 |
| --- | --- |
| `src/storage/notes.rs` | 改自 `src-tauri/src/services/notes.rs` |
| `src/storage/json_io.rs` | 改自 `src-tauri/src/json_io.rs` |
| `assets/icon.ico` | `src-tauri/icons/icon.ico` |

## 数学公式与字体

数学公式由 [RaTeX](https://github.com/erweixin/RaTeX) 在本机排版。构建时，`ratex-katex-fonts` 将 [KaTeX](https://github.com/KaTeX/KaTeX) 的 TrueType 字体嵌入程序。字体采用 [SIL Open Font License 1.1](licenses/KaTeX/OFL.txt)，详见[字体来源说明](licenses/KaTeX/FONT_NOTICE.txt)。

界面、正文与磁贴、代码字体从 Windows 已安装的字体中选择，不随源码分发。

## Rust 依赖

[Cargo.toml](Cargo.toml) 列出直接依赖和启用的功能，[Cargo.lock](Cargo.lock) 记录解析后的依赖版本。各依赖保留各自的许可。可在项目目录执行 `cargo metadata --locked --format-version 1` 查看依赖包声明的许可和来源。
