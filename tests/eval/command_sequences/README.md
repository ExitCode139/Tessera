# Command-sequence corpus（识别准确率语料）

Task 5 交付物（T6 扩展 fish/PowerShell）；**Task 10 的 metrics harness 复用本语料**计算识别准确率（门禁 ≥95% 含 fish——T6 退出标准 §8:327）。

每个 `*.json` 文件是一组真实 bash/zsh/fish/PowerShell 命令序列：一段 PTY 字节流（`stream`）+
期望识别出的命令块（`expected`）。Rust source of truth 在
`crates/context/tests/corpus.rs`（字节字面量构造，正确性由构造保证）；本目录的
JSON 由该文件的 `#[ignore]` 生成器派生：

```sh
cargo test -p context --test corpus -- --ignored
```

## 文件格式

```jsonc
{
  "id": "simple-ls",                 // 唯一标识（= 文件名）
  "description": "ls in a project dir",
  "stream": "\u001b]133;A\u0007...", // PTY 原始字节流（JSON 字符串；控制字符
                                     // 转义：ESC=\u001b BEL=\u0007 \r \n 等）
  "expected": {
    "block_count": 1,                // 期望块数
    "blocks": [                      // 期望块序列（与 block_count 一致）
      {
        "command": "ls",             // 命令文本（多行命令含 \n）
        "cwd": "/home/dev/proj",     // 工作目录；无法提取时 null
        "exit_code": 0,              // 退出码；退化块为 null
        "structured": true           // false = 退化块（无标记流）
      }
    ]
  }
}
```

## 字节流模型（与 Task 3 契约 + PTY 实际行为一致）

每个命令块的字节顺序：**A → prompt 装饰 + 命令 echo → B → 输出 → C → D;rc**。
**fish 规范形态无 C**：`A → prompt+echo → B → 输出 → D;rc`——fish ≥ 4 原生
`133;D;<code>` 与脚本 D 同处输出末位、解析等价（见 `corpus.rs::fish_block`
与 `session::integration::fish_script` 文档；fish 4.x 原生参数化标记共存解析
另有接口测试钉扎）。

- 标记 BEL（`\u0007`）终止：`ESC]133;A` / `ESC]133;B` / `ESC]133;C` /
  `ESC]133;D;<code>`。
- **命令 echo 落在 A→B prompt 段内**（用户键入 → tty 回显 → Enter），以 `\r\n`
  结尾；prompt 装饰为 `<cwd> $ `（bash/zsh/fish/PowerShell 集成 prompt；fish
  经 `prompt_pwd` home 缩写 `~`）或 `<cwd> # `（root）。
- B→C 为命令输出；C→D 间无内容。
- 退化条目（`tui-*-degraded`）**无任何标记**：全屏 TUI 输出（vim/htop）+ CSI
  序列（`\u001b[2J` 等），期望 `structured=false`（设计文档 §4.5(5)）。

> 注：`crates/context/tests/blocks.rs` 的 `splits_marked_stream_into_one_block`
> 等 brief 测试使用**合成模型**（命令文本在 B→C 段、prompt 段无 echo）。组装器
> 以"prompt 段是否含换行"判别两种模型并分别处理；本语料采用**真实模型**
> （echo 在 A→B），故准确率数字反映解析器对真实 PTY 流的处理能力。

## 覆盖类别（33 条目）

简单命令、非零退出码（1/2/137）、cwd 变更 / cd 后执行（多块）、多行命令、
heredoc、快速连续命令（3 块）、管道、引号、zsh `~` 缩写 cwd、root `#` prompt、
全屏 TUI 退化（vim/htop）、**fish**（无 C 规范形态、`prompt_pwd` `~` 缩写、
多行 for 循环、退出码 1）、**PowerShell**（Windows cwd、`Set-Location`、
原生命令退出码 `cmd /c exit 1` → D;1、多行 foreach）。

per-shell 分解（T6）：bash 19 / zsh 3 / fish 5 / powershell 4 / tui-degraded 2。

## 准确率指标

`crates/context/tests/corpus.rs::corpus_identification_accuracy` 对每条流跑
`Osc133Parser` + `BlockAssembler::feed_all`，比对实际块与期望块的
`command` / `cwd` / `exit_code` / `structured` 四字段：

- **ENTRY accuracy** = 全字段匹配且块数一致的条目数 / 总条目数。
- **BLOCK accuracy** = 匹配块数 / 期望块总数。

断言 ENTRY accuracy ≥ 95%（T6 退出标准 §8:327，含 fish；Phase 0 基线 90% 已
被覆盖）。当前：**100% / 100%**（33 条目 / 39 块）。Task 10 的 harness 直接
消费本目录 JSON 复算该指标（门禁同步提至 95%，含 per-shell 分解输出）。

## 批次喂入（feed_all）vs 流式 push：退化切片差异

**批次喂入不应用 ≥2s 时间切片。** `BlockAssembler::check_time_gap`（≥`DEGRADED_GAP_SECS`
秒无标记 → 切新退化块）**只在 `push` 路径运行**；`feed_all` 把无标记文本**整段**累积为
一个退化块（每次调用至多 flush 一次），不做时间切片。本语料的准确率测试用 `feed_all`，
故对退化条目只断言"产出 `structured=false` 块"，不涉切片时机。

**Task 10 的 scrollback 回放应走流式 `push` 路径**（逐 `SessionEvent::Output` 喂入），
以获得切片忠实的语义（长时间无标记的 TUI 输出会按 ≥2s 间隔切成多个退化块，而非糊成
一块）。`push` 为 lossless（返回本次事件完成的全部块），适合逐事件回放。