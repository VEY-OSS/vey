# HTTP 缓存

本文档描述 `vey-proxy` 进程内的 HTTP 对象缓存。存储协议用 S3。ICAP 审计服务不保存对象，也不决定命中。

进程内所有 server 共用一组 cache 对象。每个 server 引用其中一个，并声明自己的 profile：`forward` 或 `cdn`。索引、热文件和 S3 客户端属于 cache 对象，不属于某条连接。

## 现状

转发任务在解析完请求头、做完 ACL 之后就连接源站，然后才进入 ICAP。

| 流量 | 入口 | 源站连接发生的位置 |
| --- | --- | --- |
| 正向明文 HTTP | `HttpForwardTask::run_forward` | `get_prepared_alive_connection` / `get_new_connection` |
| 正向 MITM HTTP/1 | `H1InterceptObject` 收到请求后调用 `H1ForwardTask` | 进入 HTTP 之前，拦截用的源站 TLS 已经建立。`rsp_io.ups_r` / `ups_w` 已存在 |
| 正向 MITM HTTP/2 | `H2ForwardTask::forward` | `do_forward` 开头就 `h2s.ready()`，源站流已经打开 |
| 公网反向代理 | `http_guard` 的 H1 `run_forward`、H2 `do_forward` | H1 在 `prepare_upstream` 之后取连接；H2 在 `checkout_or_connect` |
| 内网反向代理 | `http_expose` 的 `run_forward` | `prepare_upstream` 之后 `get_prepared_alive_connection` |

`REQMOD` 的现有 `xfer` 要持有源站 writer，一边适配一边把请求写到源站。`REQMOD` 回封装 HTTP 响应时走 `send_adaptation_error_response`：`should_close = true`，源站连接丢掉。这条路径继续只用于拦截页。

每个 auditor 只有一对 `icap_reqmod_service` / `icap_respmod_service`。同一条 `REQMOD` 还服务 SMTP 和 IMAP。`task_audit_ratio` 决定这次任务是否审计。`http_expose` 拒绝配置 auditor。未拦截的 `CONNECT` 没有 HTTP 报文。

因此查找必须发生在「把这个 HTTP 请求写到源站」之前。MITM 省掉的是这一次 HTTP 交换，省不掉已经完成的源站 TLS 握手。

## 第一版行为

第一版同时覆盖两个 profile，按下面的顺序交付。配置和索引结构一次定完，避免后面改键。

1. cache 对象、S3、内存索引、本地热文件。CDN profile 接到 `http_expose` 和 `http_guard` 的 HTTP/1。
2. `http_guard` 的 HTTP/2、清除命令、索引快照、负缓存、`stale-while-revalidate`。
3. `forward` profile 接到 `http_proxy`：无 body 的 `REQMOD` 决策，命中后再做 `RESPMOD`。
4. 同一套 `forward` 逻辑接到 `inspect/http` 的 HTTP/1 和 HTTP/2。

第一版缓存的响应：

- 方法是 `GET`。`HEAD` 只读取已有的 `GET` 条目，不单独填充。
- 状态码 `200`。CDN 还可以按站点配置缓存 `301`、`308`、`404`、`410`。
- 有明确新鲜度。见下文公式。
- `Content-Encoding` 缺失或为 `identity`。
- `Vary` 缺失，或 `Vary` 只有 `Accept-Encoding`。
- 完整 body，长度不超过 `max_object_size`。
- 写入的是源站原始响应。`RESPMOD` 改写过 body 时不写入。

后续再做：Range / `206`、按客户端 `If-None-Match` 回 `304`、多 `Vary` 维、gzip 变体、启发式新鲜度、多进程共享索引、`CONNECT` 隧道。

## 配置

cache 与 `auditor`、`server` 同级，在 `vey-proxy/src/config/mod.rs` 的 `load_doc` 和 `reload_doc` 里都要加载。

```yaml
cache:
  - name: edge
    store:
      type: s3
      endpoint: https://s3.example.net
      region: us-east-1
      bucket: vey-cache
      prefix: v1
      force_path_style: true
      access_key_id: cache-writer
      secret_access_key: "..."
    index_capacity: 100000
    spool_dir: /var/spool/vey-proxy/edge
    hot_max_size: 10G
    hot_admit_max_object: 8M
    max_object_size: 64M
    max_ttl: 1d
    min_ttl: 0s
    fill_wait_timeout: 30s
    s3_timeout: 5s
    snapshot_interval: 60s
```

`force_path_style` 默认 `true`，这样 MinIO 和 AWS 都能用。`secret_access_key` 的文件权限由部署保证。`s3_timeout` 同时用于 GET、PUT 和 DELETE 的单次调用。

server 用名字引用 cache，并声明 profile：

```yaml
server:
  - name: fwd
    type: http_proxy
    cache: edge
    cache_profile: forward
  - name: edge
    type: http_guard
    cache: edge
    cache_profile: cdn
  - name: origin-side
    type: http_expose
    cache: edge
    cache_profile: cdn
```

配置校验：

- `http_proxy`，以及会进入 `inspect/http` 的 server（带 auditor 的 socks、透明代理、stream），`cache_profile` 只能是 `forward`。
- `http_guard` 和 `http_expose` 只能是 `cdn`。
- 没写 `cache` 的 server 行为与现在相同。
- 两个 profile 可以引用同一个 cache 对象。键空间用 namespace 分开。

CDN 站点在现有 `site.http` 下增加：

```yaml
http:
  cache:
    enable: false
    ttl: 10m
    swr: 1m
    negative_ttl: 30s
```

server 配了 `cdn` 之后，站点默认 `enable: false`。打开的站点才参与缓存。`ttl` 覆盖源站新鲜度。`swr` 是过期后仍可直接回源站副本的时间，默认 `0s`。`negative_ttl` 只作用于 `404` 和 `410`，默认 `0s`，表示不缓存。`forward` profile 不读 `site.http.cache`。

热更新沿用 auditor 的方式：同名 cache 换成新的 `Arc` 配置和新的 S3 客户端。进行中的填充继续用旧 `Arc`。索引不清空。bucket 或 prefix 变了之后，旧条目的 GET 会 `404`，索引删掉这条，当作未命中。

## 缓存键

键是一段 UTF-8 文本，字段用 `\n` 分隔。S3 对象名是这段文本的 SHA-256 十六进制。

```text
v1
{namespace}
{METHOD}
{scheme}
{host}
{port}
{path}
{query}
{accept-encoding}
```

- `namespace`：`forward` profile 固定为 `fwd`。`cdn` 为 `site/{site.id}`。site id 用 `NodeName` 的原文。
- `METHOD` 大写。`HEAD` 查找时改用 `GET`，因此与对应的 GET 共用条目。
- `scheme` 是客户端看到的 `http` 或 `https`，不是源站回源用的 scheme。`http_proxy` 用现有的 `is_https`。MITM 用外层被拦截的连接。反向代理用客户端到 `http_guard` / `http_expose` 的 scheme。
- `host` 用已解析的 host，ASCII 小写。`port` 为 `0` 时 http 记 `80`，https 记 `443`。
- `path` 用 origin-form。绝对 URI 先剥掉 scheme 和 authority。空 path 写成 `/`。保留原始百分号编码，不解码、不重排。
- `query` 不带前导 `?`。没有 query 就是空行。保留原始顺序。
- `accept-encoding`：响应没有 `Vary` 时写 `-`。`Vary` 恰好是 `Accept-Encoding` 时，把请求里全部 `Accept-Encoding` 值按出现顺序用 `, ` 拼起来，再转小写、去掉首尾空白。请求没有该头时写 `-`。

`http_guard` 与 `http_expose` 引用同一个 cache、同一个 site id 时，同一条公网 URL 命中同一对象。源站 IP 不进键。

## 能否读写

请求在查找前就被排除，索引不会被碰到：

| 条件 | 结果 |
| --- | --- |
| 方法不是 `GET` / `HEAD` | 走现有转发 |
| 存在 body：`Content-Length > 0`，或 `Transfer-Encoding`，或 H2 的 body 流在头之后还有数据 | 走现有转发 |
| `Authorization`、`Proxy-Authorization`、`Range`、`If-Range`、`Upgrade`、`Expect` | 走现有转发 |
| 请求 `Cache-Control: no-store` | 走现有转发 |
| CDN 站点 `http.cache.enable` 不是 true | 走现有转发 |
| WebSocket、`CONNECT`、FTP over HTTP | 不进入缓存代码 |

请求带 `Cookie` 仍然查找。`Cookie` 不进键。响应能不能写入由响应头决定。

请求 `Cache-Control: no-cache` 或 `Pragma: no-cache`：有条目就走再验证，没有条目就当未命中。

响应同时满足下面条件才写入：

- 最终状态是 `200`。CDN 另允许带明确新鲜度的 `301`、`308`。`404`、`410` 只在站点 `negative_ttl > 0` 时写入，新鲜度用 `negative_ttl`，忽略源站给的 max-age。
- 计算出的新鲜度大于 0。
- 没有 `Cache-Control: no-store`、`private`、`no-cache`，也没有 `s-maxage=0`。
- 没有 `Set-Cookie`。
- `Vary` 缺失，或去掉空白后等于 `accept-encoding`（大小写不敏感）。出现 `*` 或其他字段名则不写入。
- `Content-Encoding` 缺失或为 `identity`。
- body 已完整读完，且 `0 < body_len <= max_object_size`。`301` / `308` / `404` / `410` 允许空 body。
- 这次没有 `RESPMOD`，或 `RESPMOD` 的结束状态是 `OriginalTransferred`。`AdaptedTransferred` 不写入。拦截页不写入。

`HEAD` 未命中时照常回源，不创建条目。

## 新鲜度

时间点用收到完整响应头的时刻 `response_time`。`Date` 缺失时用 `response_time`。`Age` 缺失时按 0。

```text
apparent_age = max(0, response_time - Date)
current_age  = apparent_age + Age + (now - response_time)
```

新鲜度寿命，命中第一条存在的值：

1. CDN 站点配置了 `ttl` 时用 `ttl`。`forward` 没有这一层。
2. 响应 `Cache-Control: s-maxage`。
3. 响应 `Cache-Control: max-age`。
4. `Expires - Date`。差值小于等于 0 视为没有新鲜度。

得到寿命后再夹到 `[min_ttl, max_ttl]`。`negative_ttl` 已经是最终寿命，只夹 `max_ttl`。没有任何一条寿命时不写入。

`current_age < freshness` 为新鲜命中。否则条目过期。

过期之后：

- `forward`：向源站发条件 GET。有 `ETag` 就带 `If-None-Match`，否则有 `Last-Modified` 就带 `If-Modified-Since`。两个都没有则当未命中，删掉条目。
- `cdn` 且 `now < response_time + freshness + swr`：先把过期副本回给客户端，同时只允许一个后台条件 GET。后台得到 `304` 就延长条目；得到新的可缓存 `200` 就替换；失败则保留旧条目直到 `swr` 结束。
- 其他过期：与 `forward` 一样同步再验证。

条件 GET 的结果：

- `304`：用新的 `Date`、`Age`、`Cache-Control`、`Expires` 更新条目的时间和寿命，body 和校验器沿用旧的。客户端仍收到缓存里的原始状态码和 body。任务日志里 `origin_status` 记 `304`。
- 新的可缓存响应：替换条目。
- `5xx` 或连接失败：`forward` 把错误回给客户端。`cdn` 在 `swr` 窗口内继续回旧副本。

## 索引与对象

索引条目：

```text
key                 上文的规范文本
status              u16
response_time       unix 毫秒
date                unix 毫秒
age_seconds         u64
freshness_seconds   u64
etag                可空
last_modified       可空
header_blob         端到端响应头的原始字节，长度不超过该 server 的 rsp_hdr_max_size
body_len            u64
body_sha256         32 字节
hot                 本机热文件是否可用
last_access         用于 LRU
```

写入前去掉这些 hop-by-hop 头：`Connection`、`Keep-Alive`、`Proxy-Connection`、`Transfer-Encoding`、`Upgrade`、`Proxy-Authenticate`、`Proxy-Authorization`、`TE`、`Trailer`，以及 `Connection` 点名的头。不保存 `Proxy-Status`。

索引是进程内分片 map 加按条目数的 LRU，容量为 `index_capacity`。淘汰时异步 `DeleteObject`，失败就留下 S3 孤儿，下次启动不会再引用它。

快照写在 `{spool_dir}/index.snapshot`。先写同目录临时文件，再 `rename`。文件以 `u32` 版本 `1` 开头，后面是长度前缀的条目。版本不符或校验失败时忽略快照，从空索引启动。`snapshot_interval` 周期写。进程退出时再写一次。快照不上传 S3。

S3 对象：

```text
{prefix}/body/{namespace}/{sha256(canonical key)}
```

`namespace` 里的 `/` 保留，因此 CDN 对象按 site 分前缀。对象内容是解码后的 body，不是 chunked 帧。用户元数据：

- `x-amz-meta-sha256`：body 的十六进制 SHA-256
- `x-amz-meta-status`：状态码

body 小于等于 8 MiB 时 `PutObject`。更大时分片上传，分片大小 8 MiB。替换是对同一个 key 再 PUT。删除是 `DeleteObject`。

热文件路径：`{spool_dir}/hot/{sha256[0..2]}/{sha256}`。填充用的临时文件：`{spool_dir}/tmp/{uuid}`。`body_len <= hot_admit_max_object` 时，上传成功后把临时文件 `rename` 成热文件，并受 `hot_max_size` 的字节 LRU 约束。更大的对象上传完就删临时文件，命中时从 S3 流式读取。

两个进程写同一个规范键会写同一个 S3 对象，内容都是该 URL 的 body。各进程有自己的内存索引，所以会重复回源，不会写坏对象。第一版不做跨进程索引。

## 运行时接口

新模块放在 `vey-proxy/src/cache/`。配置解析放在 `vey-proxy/src/config/cache/`。server 启动时按名字取出 `Arc<CacheHandle>`，放进 server 上下文。MITM 路径把同一个 handle 放进 `StreamInspectContext`，与 `AuditHandle` 并列。

对转发任务暴露四个操作：

```text
lookup(request) -> Hit(object) | Stale(object) | Miss | Bypass
begin_fill(key) -> Leader | Follower(wait)
admit(key, headers, body_tee) -> Store | Drop
abort_fill(key)
```

`CacheHandle` 内部持有索引、热层、S3 客户端和 singleflight 表。S3 调用失败不返回给客户端当作任务失败，除非这次本来就是命中且热层也没有 body，那时改为未命中并继续回源。

## 插入点

查找成功并且决定用缓存回复时，函数直接写客户端并返回。不调用 `get_prepared_alive_connection`、`checkout_or_connect`、`make_new_connection`。MITM 里源站 IO 已经在手上，命中路径不读 `ups_r`、不写 `ups_w`。

### http_proxy

`HttpForwardTask::run_forward`。ACL、用户信号量和 `audit_task` 都已经确定，下一行目前是 `get_prepared_alive_connection`。

1. 请求有 body、或方法不是 GET/HEAD：保持现状。
2. `cache_profile == forward` 且这次 `audit_task` 有 `REQMOD`：先做无 body 的 REQMOD 决策。拦截响应按今天的 `HttpErrResponse` 回给客户端。改写了 URI 或 Host 时，用改写后的值组键。
3. `lookup`。
4. 新鲜命中：写响应。需要审计时，把缓存 body 送进现有 `RESPMOD`，再写客户端。
5. 过期：不取空闲源站连接之前的逻辑不变，但发出的是条件 GET。完成后再 `admit`。
6. 未命中：现有连接和转发。响应可缓存时 `admit`。

### http_guard / http_expose 的 HTTP/1

`run_forward` 里，站点限速和并发检查之后、`prepare_upstream` 之前。

1. 站点缓存未开启，或请求被排除：保持现状。
2. `lookup`。CDN 命中不调用 `REQMOD` 和 `RESPMOD`。
3. 新鲜命中或处于 `swr` 窗口：写客户端。`swr` 另起一个任务做条件 GET，不占用这条客户端连接。
4. 未命中或需要同步再验证：现有的 `prepare_upstream` 和转发。填充只记录源站原始 body。

### http_guard 的 HTTP/2

`H2ForwardTask::do_forward` 里，`checkout_or_connect` 之前。命中用 `SendResponse` 写 HEADERS 和 DATA，不打开源站流。`END_STREAM` 在 body 写完时带上。

### MITM HTTP/1

`vey-proxy/src/inspect/http/v1/mod.rs` 里，构造 `H1ForwardTask` 之后、调用 `adapt_with_io` 或 `forward_with_io` 之前。`RequestWithoutIo` 和 `RequestWithIO` 两个分支都要经过查找。

命中时不碰 `rsp_io` 的源站一侧，所以现有的「源站提前来数据则断开」逻辑不会被命中触发。客户端 pipeline 继续。`CONNECT` 和 `Upgrade` 分支不经过查找。

### MITM HTTP/2

`inspect/http/v2/forward/mod.rs` 的 `forward`，在 `do_forward` 调用 `h2s.ready()` 之前返回命中结果。源站 H2 连接可以继续留给同连接的其他流。这个流不向源站发送 HEADERS。

## 无 body 的 REQMOD

只在 `forward` profile、这次任务确实要审计、并且请求没有 body 时使用。

在 `vey-icap-client` 增加与 `xfer` 并列的决策接口。它从现有连接池取一条 ICAP 连接，发送 `REQMOD`，封装为 `req-hdr` 加 `null-body`，读完 ICAP 响应后把连接还回池里。不接受源站 writer。

返回三种结果，对应今天 `xfer` 已经产生的结束状态：

- 未改写。用客户端原始 URI 组键。
- 改写了请求头。用改写后的 method、URI、Host 组键，未命中时现有转发使用改写后的请求。
- 封装了 HTTP 响应。按今天的拦截页路径写给客户端，`should_close` 保持现状。不查缓存。

ICAP 连接失败时遵循该服务现有的 `bypass`：bypass 则当作未改写并继续查缓存；否则任务失败，与今天 `InternalAdapterError` 相同。

有 body 的请求第一版不查缓存，因此不需要在 body 传完之前做 REQMOD。SMTP / IMAP 不调用这个接口。

## 命中时写回客户端

命中响应保持客户端原来的 keepalive，不把 `should_close` 设为 true。

写给客户端的头来自 `header_blob`，再加：

- `Age`：`current_age` 的秒数。
- 本 hop 本来就会追加的 `Via`。
- `Content-Length`：`body_len`。不使用 `Transfer-Encoding: chunked`。
- H2 要去掉 connection-specific 头，沿用 `HttpAdapterErrorResponse::to_h2_headers` 那套过滤。

`HEAD` 命中只写头，不写 body。

`forward` 且这次 `audit_task` 有 `RESPMOD` 时，用缓存 body 构造一个 `AsyncBufRead`，调用现有 respmod `xfer`。结束状态：

- `OriginalTransferred`：客户端收到的就是缓存 body。
- `AdaptedTransferred`：客户端收到改写后的响应。索引仍保留源站原文，下次命中再扫。
- ICAP 失败：与今天源站响应上的 `RESPMOD` 失败相同，该 bypass 就 bypass。不删除索引条目。

`audit_task` 为 false 时，命中直接回原文。这与今天抽样未选中的请求不进 ICAP 一致。

CDN 命中不进入 `REQMOD` / `RESPMOD`。

## 填充

同一个规范键同时只有一个 leader。后来的请求是 follower，最多等待 `fill_wait_timeout`。

1. leader 走现有回源。读响应头时先判断资格。不合格就发布 `Drop`，follower 各自回源。不合格响应不合并 body。
2. 资格通过后，解码后的 body 一边交给客户端（以及可选的 `RESPMOD`），一边写入 `{spool_dir}/tmp/{uuid}`，同时计算 SHA-256。tee 点在 `HttpBodyReader` 解码之后，不保存 chunked 帧。
3. `RESPMOD` 若改写 body，leader 仍把原文写入临时文件，但结束时删除临时文件并发布 `Drop`。follower 已在等待的，改为各自回源。
4. body 超过 `max_object_size`：停止写入临时文件，客户端继续收完。发布 `Drop`。
5. 客户端中途断开：若仍有 follower，leader 继续把源站 body 读进临时文件；若没有 follower，停止读取，不上传。
6. 完整且仍合格：`PutObject` 或分片上传。S3 返回成功且元数据里的 sha256 与本地一致，才发布 `Hit`。然后按热层规则保留或删除临时文件。
7. follower 收到 `Hit` 后按命中路径写自己的客户端，包括自己的 `RESPMOD` 抽样。等待超时则自己回源，并且不再写入索引。

单进程内的 singleflight 用 `watch` 通道按键挂起。leader 任务结束时一定要 `abort_fill`，避免键永久占着。

## 清除

控制面沿用 capnp，增加与 `site_group_control` 同级的 cache 接口。`vey-proxy-ctl` 增加：

```text
vey-proxy-ctl cache <name> purge --url https://cdn.example/a/b
vey-proxy-ctl cache <name> purge-site --site <site-id> [--path-prefix /assets/]
```

`purge --url` 删除 `fwd` 与指定 URL 对应的条目；反向代理的 URL 还要带 `--site`，因为键里有 site id。`purge-site` 只扫描该 site 的 namespace。`--path-prefix` 匹配规范键里的 path 字段，按字符串前缀。

清除做两件事：从内存索引移除，再 `DeleteObject`。热文件一并删除。S3 删除失败时索引已经没有这条，对象成为孤儿。

`purge-site` 不列出 S3 bucket。只遍历本进程索引。

## 日志和指标

`HttpForwardTaskNotes` 增加 `cache_status`。任务日志在 `HttpForward`、`H2Forward` 和 intercept 的同名字段里输出：

| cache_status | 含义 |
| --- | --- |
| `bypass` | 请求被排除 |
| `miss` | 查找过，没有可用条目 |
| `hit` | 用了新鲜条目 |
| `stale` | 用了 `swr` 窗口里的过期条目 |
| `revalidated` | 条件 GET 得到 `304` 或替换了条目 |
| `fill_error` | 回源成功但 S3 写入失败 |

纯命中时 `origin_status` 为 0，`rsp_status` 为写给客户端的状态码。`revalidated` 且源站返回 `304` 时，`origin_status` 为 `304`，`rsp_status` 为缓存对象的状态码。

指标名：

```text
cache.lookup.hit
cache.lookup.miss
cache.lookup.bypass
cache.lookup.stale
cache.fill.store
cache.fill.drop
cache.fill.error
cache.s3.get
cache.s3.put
cache.s3.delete
cache.s3.error
cache.index.entries
cache.hot.bytes
```

标签用 cache 对象名和 profile。site id 只出现在任务日志里，不进指标标签。

## 失败

| 事件 | 客户端看到的结果 | 索引 |
| --- | --- | --- |
| 命中后热文件丢失，S3 GET 失败或超时 | 改走未命中回源 | 删除该条目 |
| S3 GET 成功但 sha256 不符 | 改走未命中回源 | 删除该条目并 DeleteObject |
| 回源成功，S3 PUT 失败 | 客户端已经拿到 body，任务成功 | 不发布条目，删临时文件 |
| 快照损坏 | 进程正常启动 | 空索引，S3 上的旧对象不再被引用 |
| 填充中 leader 所在任务 panic 之外的正常取消 | follower 超时后自己回源 | `abort_fill` 释放单飞槽 |

S3 超时或错误不转换成 `ServerTaskError`，除非回源本身失败。回源失败保持今天的错误响应。

## 测试

第一期用本地 S3（path-style）覆盖：

- 两次 GET 同一 URL，第二次 `cache_status=hit`，且没有新的源站连接。
- `http_expose` 与 `http_guard` 使用同一 site id 时共用条目。
- 不同 site id、不同 scheme、不同 query 顺序不共用。
- `Set-Cookie`、`private`、`no-store`、`Vary: *`、`Vary: Cookie`、带 `Content-Encoding: gzip` 的响应不写入。
- `Authorization`、`Range`、带 body 的 GET 不查找。
- 超过 `max_object_size` 的响应回给客户端且不写入。
- 新鲜度到期后条件 GET 得到 `304`，body 不变，`Age` 按新的 `response_time` 计算。
- S3 GET 超时后退回回源，客户端仍收到源站响应。
- 同一键的并发未命中只有一个源站请求，follower 在 leader 上传成功后命中。
- 命中响应保持客户端 keepalive。连续两个 GET 走同一条客户端连接，第二条为 hit。

第三期再加：无 body `REQMOD` 改写 Host 后按新 URL 命中；`REQMOD` 返回拦截页时不查缓存；命中后的 `RESPMOD` 改写只影响这一次客户端响应，下一次命中仍把原文送进 `RESPMOD`。

第四期再加：MITM 命中时源站 TLS 连接上没有新的 HTTP 请求字节。
