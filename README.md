# SegmentLex

SegmentLex 是一个小型、可嵌入、无第三方运行依赖的全文索引。它把文档写入不可变段，保存字段内词位、原文 UTF-8 偏移和字段长度；目录代负责原子发布、删除视图与固定快照；查询支持词项、字段、前缀、布尔和短语；BM25 只使用当前快照的活文档统计；合并把活文档重写为新段并通过单次清单切换发布。

## 快速演示

```bash
cargo run -- demo /tmp/segmentlex-demo
cargo run -- query /tmp/segmentlex-demo 'body:"term positions" OR title:merge'
cargo run -- merge /tmp/segmentlex-demo
```

库入口是 `Catalog`、`IndexWriter`、`Snapshot::search` 和 `merge::Merger`。`Snapshot` 固定创建时的清单和 tombstone，后续删除不会改变旧快照。结果先按 BM25 降序、再按稳定文档键排序；高亮范围始终是原始字段 UTF-8 字节范围。

## 持久格式与故障边界

`segments/*.slx` 是带魔数的长度前缀二进制文件。v1 使用绝对位置，v2 使用首位置加差分位置；两者由同一生产读取器校验文档序、位置序和偏移数量。`examples/make_v1.rs` 是真实 v1 写入入口。清单先写不可变的 `manifests/manifest-*.txt`，再以原子替换更新 `CURRENT`。生产 API 的 `FaultPoint` 只暴露稳定的发布边界，便于验证段已落盘但清单未推进、以及清单推进后进程停止的恢复结果。

## 查询语法

- `rust`：所有字段的词项。
- `title:rust`：字段词项。
- `body:"term positions"`：字段内精确短语。
- `pre*`：有界词典前缀展开。
- `a AND b`、`a OR b`、`NOT a` 和括号。相邻主表达式等价于 `AND`。

输入文档的 key 和字段名不可为空，同批 key、同文档字段名必须唯一。当前基线不提供在线 schema 变更、同义词图和 Top-K 上界剪枝；这些是冻结源码上的独立扩展空间。分批游标与跨进程恢复由 `segmentlex::cursor` 提供，见下节。

## 分批游标与进程恢复

`Snapshot::search` 一次返回截断后的结果；需要稳定分批、断点续读时使用游标。游标令牌是形如 `slxcur1.<base64url(payload)>.<base64url(HMAC-SHA256)>` 的不透明字符串，密钥保存在索引目录的 `cursors/secret.key`（首次使用时用 OS 随机数生成，权限 0600），令牌本身不含密钥，客户端无法伪造绑定其他查询、排序、代或位置的游标。

令牌的已签名负载绑定四件事：

1. **规范查询**：`Expr` 的确定性字节编码，等价表面语法（空白、括号、相邻 AND、词项大小写折叠）收敛为同一编码；字段名保持大小写敏感；
2. **排序合同**：固定的 BM25 降序 + 文档 key 升序总序、合同版本、`Bm25 { k1, b }`，以及影响结果集/高亮的 `prefix_limit`、`highlight_context`；
3. **固定目录代**：创建时的 `Generation`。每次翻页都从 `manifests/manifest-<代>.txt` 与该清单引用的不可变 `segments/*.slx` 重建该代快照，之后的删除、写入、合并只发布新代，绝不改变后续页；
4. **最后一个结果**：上一页末条命中的精确 `score` 位模式与稳定 key。翻页时在该代完整有序流中定位该边界并按总序切片，因此并列分数文档按 key 严格穿过边界，既不重复也不跳过。

用法（进程内句柄）：

```rust
use segmentlex::{Catalog, QueryParser, SearchOptions};
use segmentlex::cursor::CursorConfig;

let catalog = Catalog::open("/tmp/segmentlex-demo")?;
let expr = QueryParser::default().parse("body:\"term positions\" OR title:merge")?;
let opts = SearchOptions::default();
let mut cursor = catalog.create_search_cursor(
    &expr, &opts,
    CursorConfig::default().page_size(2).ttl(std::time::Duration::from_secs(600)),
)?;
loop {
    let page = cursor.next_page()?;   // CursorPage { hits, token, has_more, delivered, .. }
    for hit in &page.hits { println!("{}\t{:.6}", hit.key, hit.score); }
    if !page.has_more { break; }
}
cursor.close()?;                       // 提前释放代租约；不调用也会在 TTL 到期后释放
```

进程重启后，只凭上一页返回的 `page.token`（或 `cursor.token()`）与**相同**的查询和 `SearchOptions` 即可继续同一次读取：

```rust
let catalog = Catalog::open("/tmp/segmentlex-demo")?;
let mut cursor = catalog.resume_search_cursor(&token, &expr, &opts)?;
let page = cursor.next_page()?;
```

无状态逐跳协议也可直接使用 `Catalog::advance_cursor(&token, &expr, &opts)`，它返回的 `CursorPage.token` 是推进后的新令牌；`Catalog::close_cursor(&token)` 关闭游标。查询或排序参数与绑定合同不一致、令牌 MAC 校验失败、游标过期/已关闭，或绑定代的清单/段文件缺失损坏（代不可恢复）时，一律返回 `CursorError` 且**不写新位置、不推进原令牌**；旧令牌可在修正参数后重试。

持久化与清扫边界：每个活动游标在 `cursors/<128-bit-id>.cur` 写有原子替换的租约记录（代、绝对到期毫秒、进度、合同指纹）。`Catalog::collect_garbage` 会先剪除过期记录，再把所有活动游标（以及进程内 `Snapshot` 租约）所钉代的清单中的段文件加入保护集，只删除未被任何当前清单/租约引用的 `.slx`；游标 `close` 或到期剪除后，旧代文件才可被清扫。清单文件本身从不被 GC 删除。

命令行协议（每个 `next` 都是独立进程，可直接验证重启续读）：

```bash
segmentlex cursor create /tmp/segmentlex-demo 'body:"term positions" OR title:merge' --page-size 2
segmentlex cursor next   /tmp/segmentlex-demo <TOKEN> 'body:"term positions" OR title:merge'
segmentlex cursor close  /tmp/segmentlex-demo <TOKEN>
```

## 验证

```bash
cargo test --all-targets
cargo test --test cursor --test cursor_api
cargo run --example make_v1 -- fixtures/legacy-v1.slx
cargo run -- demo /tmp/segmentlex-demo
```

