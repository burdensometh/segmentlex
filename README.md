# SegmentLex

SegmentLex 是一个小型、可嵌入、无第三方运行依赖的全文索引。它把文档写入不可变段，保存字段内词位、原文 UTF-8 偏移和字段长度；目录代负责原子发布、删除视图与固定快照；查询支持词项、字段、前缀、布尔和短语；BM25 只使用当前快照的活文档统计；合并把活文档重写为新段并通过单次清单切换发布。文档更新沿用同一个稳定 key：一个批次可以混合新增与替换，替换以“新段承载完整新版本 + 清单标记旧出现为 superseded”的方式原子发布，不需要先删除再换 key。

## 快速演示

```bash
cargo run -- demo /tmp/segmentlex-demo
cargo run -- query /tmp/segmentlex-demo 'body:"term positions" OR title:merge'
cargo run -- merge /tmp/segmentlex-demo
```

也可以用 TSV（每行 `key<TAB>field<TAB>text`，同一 key 可跨多行）提交一个新增与替换混合的原子批：

```bash
printf 'doc-a\ttitle\tStable key update\ndoc-a\tbody\tnew complete version\ndoc-e\ttitle\tNew key\n' > batch.tsv
cargo run -- upsert /tmp/segmentlex-demo batch.tsv
cargo run -- stats /tmp/segmentlex-demo
```

库入口是 `Catalog`、`IndexWriter`、`Snapshot::search` 和 `merge::Merger`。`Snapshot` 固定创建时的清单和 tombstone，后续删除不会改变旧快照。结果先按 BM25 降序、再按稳定文档键排序；高亮范围始终是原始字段 UTF-8 字节范围。

## 稳定 key 的混合新增/替换批

更新文档时直接沿用文档的稳定 `key`，不要先 `delete` 再用新 key 写入。`Catalog::upsert_documents`（以及 `IndexWriter::upsert(DocumentBatch)`，别名 `replace`/`update`/`put`）接受任意混合批次：key 不在当前可见视图中就是新增，key 已存在就是用批内这份**完整文档**替换旧版本。既有的 `Catalog::add_documents` 与 `IndexWriter::commit(DocumentBatch)` 现在走同一套混合批语义；需要基线“key 已存在即冲突”的纯新增契约时，使用 `Catalog::add_documents_strict` / `IndexWriter::commit_strict`。

```rust
let mut batch = DocumentBatch::new();
batch.push(Document::new("doc-a", vec![Field::new("body", "全新的完整正文")])); // 替换
batch.push(Document::new("doc-e", vec![Field::new("body", "全新 key 的文档")])); // 新增
writer.upsert(batch)?; // 一个 generation、一个新段、一次清单切换
```

原子性与可见性约定：

- 整批先校验（非空批、key 非空、批内 key 唯一、字段名非空且同文档不重复），再把整批构建进**一个**新不可变段；任何校验失败、`AfterSegmentSync`/`BeforeManifestRename` 等提交前故障都整批失败，`generation` 与 `next_segment_id` 都不推进，磁盘上至多留下不被清单引用的孤儿段。
- 发布时新清单把每个被替换 key 的所有旧段内出现标记为 `superseded: (segment_id, key)`，新段中的完整版本是该 key 唯一可见出现；被替换 key 不会进入 `deleted`。因此新一代的查询键集合、BM25 词频统计（`Snapshot::term_stats`/`CorpusStats`/`matched_terms`）和高亮范围全部对应胜出的完整版本。
- 提交前创建的旧 `Snapshot` 持有自己的清单克隆与段 `Arc` 映射，仍读到旧版本；重开 `Catalog::open` 后，`superseded` 标记随清单持久化，查询、词频与高亮同样对应胜出版本。
- 并发冲突只允许一个结果发布：普通 `upsert` 在写锁内串行化分配段号并发布，不会产生段号/文件碰撞；需要显式乐观冲突时用 `Catalog::upsert_documents_at(base_generation, docs)`（或 `IndexWriter::upsert_at`）。若基代之后已有删除、另一批替换、新增或合并推进了 `generation`，该批返回 `CatalogError::Conflict` 且不发布任何内容，竞争方中只有一个结果生效。
- 替换之后再执行 `merge::Merger`，合并只会重写每个 key 的可见（胜出）版本并退役旧段；之后垃圾回收可删除旧段文件，重开结果不变。

## 持久格式与故障边界

`segments/*.slx` 是带魔数的长度前缀二进制文件。v1 使用绝对位置，v2 使用首位置加差分位置；两者由同一生产读取器校验文档序、位置序和偏移数量。`examples/make_v1.rs` 是真实 v1 写入入口。清单先写不可变的 `manifests/manifest-*.txt`，再以原子替换更新 `CURRENT`。清单文本除 `segment` 与 `deleted`（key 级删除墓碑）外，还包含 `superseded\t<segment-id>\t<hex-key>` 行，记录稳定 key 被替换后必须隐藏的旧段内出现；旧清单没有该行时按“每个 key 仅一个出现”的基线不变量读取。生产 API 的 `FaultPoint` 只暴露稳定的发布边界，便于验证段已落盘但清单未推进、以及清单推进后进程停止的恢复结果。

## 查询语法

- `rust`：所有字段的词项。
- `title:rust`：字段词项。
- `body:"term positions"`：字段内精确短语。
- `pre*`：有界词典前缀展开。
- `a AND b`、`a OR b`、`NOT a` 和括号。相邻主表达式等价于 `AND`。

输入文档的 key 和字段名不可为空，同批 key、同文档字段名必须唯一。当前基线有意不提供在线 schema 变更、同义词图、游标持久化和 Top-K 上界剪枝；这些是冻结源码上的独立扩展空间。

## 验证

```bash
cargo test --all-targets
cargo run --example make_v1 -- fixtures/legacy-v1.slx
cargo run -- demo /tmp/segmentlex-demo
cargo test --test stable_key_batch          # 稳定 key 混合批 / 故障回滚 / 冲突胜者 / 重开一致性
```

