# ClipboardX 子系统契约与领域知识索引 (`docs/subsystems/README.md`)

> 本目录存放 ClipboardX 核心子系统的设计真相与边界契约。
> 改动任一子系统前，请先查阅对应参考文档并对照真实源码验证。

---

## 子系统文档清单

| 领域 / 子系统 | 职责与核心内容 | 文档路径 |
| :--- | :--- | :--- |
| **11-Crate 物理隔离与三端契约** | 6 大正交 Trait、`PlatformCapabilities`、`SecretStorePolicy`、零胶水 `clipboardx-updater` 生命周期与故障单点定位 | [platform-isolation.md](platform-isolation.md) |
| **全局架构宪章与 UI 规范（SSOT）** | Workspace 严格 DAG、Rust 2024 门禁、零描边色阶与像素级 UI 参数 | [../../AGENTS.md](../../AGENTS.md) |
| **工程代码规范与强验收门禁** | 变更原则、红绿验收、多 Agent 防撞纪律与发版核查 | [../code-standards.md](../code-standards.md) |
| **实战经验教训库** | 按日期计次演进的真实踩坑记录与晋升索引 | [../../LESSONS.md](../../LESSONS.md) |

---

## 同步维护规范

1. **同提交同步更新**：凡修改了某子系统的职责边界、公开接口、状态机流转、平台兼容策略或失败降级行为，**必须在同一提交中同步更新对应的子系统文档**；纯内部重构且保持契约不变时无需改动文档。
2. **单一事实、链接真实符号**：文档描述职责、不变量与边界约束，具体细节链接真实文件路径与符号名，避免大段复制易过期的源码。
3. **严禁堆砌过程性草稿**：本目录只保留长期有效的架构真相与领域知识；临时头脑风暴或一次性执行计划严禁提交入库（`docs/superpowers/` 已被门禁禁止）。
