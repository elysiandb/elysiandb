# ElysianDB Documentation

ElysianDB turns raw JSON into a complete backend instantly.

It combines its own storage engine, designed together with the API, an auto-generated REST API, advanced querying, and an optional KV interface into a single, high-performance binary.

This document explains how to use ElysianDB, its features, configuration, storage engine, and runtime behavior.


---

## Overview

ElysianDB lets you store and query data instantly — with or without defining schemas or models.

You can:

* Use it as a **fast key–value store** (HTTP)
* Use it as an **instant backend** with **auto‑generated REST APIs**
* Combine both modes for hybrid usage

ElysianDB is designed for **developers who want to prototype, benchmark, or build simple services quickly**.

---

## Configuration

The configuration file (`elysian.yaml`) defines server behavior, storage, logging and monitoring.

### Example

```yaml
store:
  folder: /data
  shards: 512
  flushIntervalSeconds: 5
  crashRecovery: { enabled: true, maxLogMB: 100 }
  durability: default     # default | write | fsync
  memory:
    limitMB: 0            # 0 = no budget
server:
  http:
    enabled: true
    host: 0.0.0.0
    port: 8089
    cors:
      allowedOrigins: ["https://app.example.com"]
    readTimeoutSeconds: 3
    writeTimeoutSeconds: 3
    maxRequestBodyMB: 0   # 0 = 4
    maxHeaderKB: 0        # 0 = 64
    queueTimeoutMs: 0     # 0 = 10000, -1 = no limit
    allowedHosts: []      # host names accepted without authentication (see Allowed hosts)
    workers: auto         # threads that run requests, auto = 2 per CPU, from 16 to 32
log:
  level: info
  format: text
  accessLog: false
  slowRequestMs: 500
  bufferLines: 5000
stats:
  enabled: true
security:
  authentication:
    enabled: true
    mode: "token" # token|basic|user
    token: "your_token"
api:
  schema:
    enabled: true
    strict: true
  index:
    workers: 4
  cache:
    enabled: true
    cleanupIntervalSeconds: 10
    maxMB: 128
    maxEntryKB: 1024
  hooks:
    enabled: true
    timeoutMs: 2000
    requestBudgetMs: 0
  query:
    workers: 0            # size of the heavy lane, 0 = half of the usable CPUs
    timeoutMs: 0          # 0 = no deadline
    maxQueued: 0          # 0 = 4 × workers, -1 = no limit
    queueTimeoutMs: 0     # 0 = 5000, -1 = wait as long as needed
    cancelOnDisconnect: true
  response:
    spoolMB: 8
  import:
    maxBodyMB: 0          # 0 = server.http.maxRequestBodyMB
adminui:
  enabled: true
monitoring:
  prometheus:
    enabled: false
```

Every key added after 0.2.4 is optional. Their defaults keep the 0.2.4 answers, except under overload, where the heavy lane answers `503` instead of letting requests pile up (see Overload and timeouts below). `store.crashRecovery.enabled`, which 0.2.4 already had, defaults to `true` when absent from the configuration.

### Configuration Fields

| Key                                  | Description                                                                           |
| ------------------------------------ | ------------------------------------------------------------------------------------- |
| **store.folder**                     | Path where data is persisted to disk. One ElysianDB process at a time can open it (see Storage engine internals) |
| **store.shards**                     | Number of shards of the KV keys and of the write locks (rounded up to a power of two) |
| **store.flushIntervalSeconds**       | Period of the checkpoints, and of the log writes when crash recovery is off. `0` writes only at `/save`, `SAVE` and shutdown (see Shutdown) |
| **store.crashRecovery.enabled**      | Writes each change to the log before answering, so that it survives a `kill -9` (see Durability). On when the key is not set |
| **store.crashRecovery.maxLogMB**     | Log written since the last checkpoint that triggers a new checkpoint. `0` or unset means 100; a value from 1 to 63 is raised to 64 with a warning; a negative value stops ElysianDB at startup (see Crash recovery limits) |
| **store.crashRecovery.maxReplayMB**  | Log that may be written while checkpoints are stopped, which bounds the replay of the next start. `0` or unset means 512; it must be at least 256 and twice `maxLogMB` (see Crash recovery limits) |
| **store.durability**                 | `default` and `fsync` sync the log once per group of writes before answering, so that acknowledged writes survive a power cut. `write` answers once the log is written, before it is synced. With `store.crashRecovery.enabled: false`, `default` and `write` write the log in the background, and `fsync` still syncs it before answering |
| **store.minFreeDiskMB**              | Free disk space under which writes are refused (see Degraded cases below). `0` (default) means 64, `-1` turns the check off |
| **store.backup.folder**              | Folder of the periodic backups. Empty by default: no periodic backup |
| **store.backup.everyMinutes**        | Period of the backups written to `store.backup.folder`. `0` (default) turns them off |
| **store.backup.keep**                | Periodic backups kept in the folder, the oldest ones are removed. `0` (default) means 7 |
| **store.memory.limitMB**             | Memory budget. The server limits its caches and the work of requests to stay within it, but the process can still hold more (see Memory budget below). `0` (default) means no budget |
| **server.http**                      | Enables and configures the HTTP REST/KV interface                                     |
| **server.http.cors.allowedOrigins**  | Origins allowed to call the HTTP API from a browser (see CORS below). Empty by default |
| **server.http.allowedHosts**         | Host names accepted when authentication is disabled, besides IP addresses, names without a dot and local names. `[]` accepts only those; `"*"` accepts every host. When the key is not set, the check only runs if `server.http.host` is a loopback address. Ignored when authentication is enabled (see Allowed hosts below) |
| **server.http.trustedProxies**       | Addresses or CIDR ranges of the reverse proxies in front of ElysianDB (see Reverse proxy below). Empty by default |
| **server.http.readTimeoutSeconds**   | HTTP read timeout. Default `3`                                                        |
| **server.http.writeTimeoutSeconds**  | HTTP write timeout. Default `3`                                                       |
| **server.http.maxRequestBodyMB**     | Largest request body. A larger body is answered `400` with the plain-text body `request body too large`, and the connection is closed. `0` (default) or a negative value means 4. `GET /api/backup` and `POST /api/restore` have no limit, and `POST /api/import` follows `api.import.maxBodyMB` |
| **server.http.maxHeaderKB**          | Largest request head (request line and headers). A larger head is answered `431` with the plain-text body `request header fields too large`, and the connection is closed. `0` (default) or a negative value means 64 |
| **server.http.queueTimeoutMs**       | Longest wait of a request before an HTTP worker takes it and, for lists, `POST /api/query` and reads by id on an entity with a `post_read` hook, before it is admitted (see Overload and timeouts). Past it, the request is answered `503` `{"error":"server busy"}` with `Retry-After: 1` and is not run; the connection of a request still waiting for a worker is also closed. `0` (default) means 10000, `-1` no limit. A request may be answered the same way earlier when the queue of the workers stays slow or full (see Overload and timeouts). `GET` and `HEAD` requests without a body to `/health` and `/ready` have a queue of their own. `api.query.queueTimeoutMs` sets the wait of the heavy lane, after admission, once a worker runs the request |
| **server.http.workers**              | Number of threads that run HTTP requests. `auto` (default), `0` or an empty value means 2 per usable CPU, at least 16 and at most 32. A number from 16 to 64 sets it; any other value stops ElysianDB at startup. Writes of keys and documents, changes to a whole entity type and transaction commits do not keep their worker while the log is synced. Imports, migrations and other administration requests still do. Each worker can hold a whole request body and check a password at the same time: a higher value needs more memory and more CPU. Keep `auto` with 1 GB of memory or less. Two more threads are kept for `/health`, `/ready` and requests that waited too long |
| **server.tcp**                       | Deprecated: the TCP port is not opened, whatever this setting says (see TCP Protocol below) |
| **server.tcp.maxLineKB**             | Longest TCP command line, newline included. A longer line closes the connection (see TCP Protocol below). `0` (default) or a negative value means 128 |
| **log.level**                        | Minimum level written: `debug`, `info` (default), `warn` or `error` (see Logging below) |
| **log.format**                       | `text` (default, logfmt) or `json`                                                    |
| **log.accessLog**                    | Writes one `info` line per HTTP request. Off by default                               |
| **log.slowRequestMs**                | HTTP requests and TCP commands slower than this are logged at `warn`. Default `500`, `0` turns it off |
| **log.bufferLines**                  | Log lines kept in memory for the Admin UI Logs page. Default `5000`, `0` turns the page off |
| **log.flushIntervalSeconds**         | Deprecated and ignored: logs are written immediately                                  |
| **stats.enabled**                    | Enables runtime metrics and `/stats` endpoint                                         |
| **api.index.workers**                | Number of index builds that run at the same time in the background                    |
| **api.cache.enabled**                | Enables REST API caching for repeated queries                                         |
| **api.cache.maxMB**                  | Size limit of the API cache. Default `128`                                            |
| **api.cache.maxEntryKB**             | Responses larger than this are not cached. Default `1024`                             |
| **api.query.workers**                | Requests that must check many documents (the heavy lane) run at most this many at a time. `0` (default) uses half of the usable CPUs (at least 1), so that the other requests keep CPUs; `ELYSIANDB_PROCS` overrides the CPU count (see Environment variables below) |
| **api.query.timeoutMs**              | Deadline of a request: the documents it checks and its hooks stop there, and the answer is `503` `{"error":"request deadline exceeded"}`. `0` (default) means no deadline |
| **api.query.maxQueued**              | Heavy requests that may wait for a slot. Past it, a heavy request is answered `503` `{"error":"server busy"}` with `Retry-After: 1`. `0` (default) means 4 × `api.query.workers` (32 per slot for the lane of expensive hooks), `-1` no limit |
| **api.query.queueTimeoutMs**         | Longest wait for a slot of the heavy lane, then `503` `{"error":"server busy"}`. `0` (default) means 5000, `-1` no limit |
| **api.query.cancelOnDisconnect**     | Stops the work of a request whose client closed the connection. Default `true` |
| **api.response.spoolMB**             | A response built by hooks, includes or `fields` is kept in memory up to this size, then in a temporary file, and sent once complete. Default `8` |
| **api.import.maxBodyMB**             | Largest body of `POST /api/import`. A larger dump is answered `400` with the plain-text body `request body too large`, and nothing is written. `0` (default) or a negative value applies `server.http.maxRequestBodyMB` |
| **api.schema.enabled**               | Enables automatic schema inference and validation                                     |
| **api.schema.strict**                | If true and schema is manual, new fields are rejected and deep validation is enforced |
| **api.cache.cleanupIntervalSeconds** | Interval for cache expiration cleanup                                                 |
| **api.hooks.enabled**                | Enables JavaScript hooks (see Hooks below)                                        |
| **api.hooks.timeoutMs**              | A hook script is stopped after this time. Default `2000`                              |
| **api.hooks.requestBudgetMs**        | Total hook time allowed for one request; past it, the remaining hooks of the request are skipped and a warning is logged. `0` (default) means no budget |
| **security.authentication.enabled**  | Enables authentication layer for all endpoints except `/health` and `/ready`. Present but empty, it stops ElysianDB at startup |
| **security.authentication.mode**     | Authentication mode: `basic`, `token` or `user`. Any other value, or no value, stops ElysianDB at startup |
| **security.authentication.token**    | Instance token used in `token` mode                                                   |
| **engine.name**                      | Storage engine: `internal`, the only one and the default. Any other value stops ElysianDB at startup |
| **adminui.enabled**                  | Enables the admin web interface                                                       |
| **monitoring.prometheus.enabled**    | Serves `GET /metrics` in the Prometheus text format (see Monitoring below). Off by default |
| **monitoring.prometheus.token**      | Bearer token for `GET /metrics`. Without it, `/metrics` takes the same credentials as the admin endpoints |

### Crash recovery limits

`store.crashRecovery.maxLogMB` starts a checkpoint once that much log has been written since the previous one. `0` or no value means 100 MB, and there is no maximum. A value from 1 to 63 is raised to 64, the minimum, and a `WARN` gives the key, the value read and the value applied. A negative value stops ElysianDB at startup with a configuration error that says which value to set.

`store.crashRecovery.maxReplayMB` only matters once checkpoints are stopped after 3 failed synchronizations of the pages (see Stopped checkpoints). Writes then go on through the log alone, and this key bounds that log: past it, writes and deletions are refused, so that the replay of the next start stays short. `0` or no value means 512 MB, and there is no maximum.

At startup, ElysianDB checks that the effective `maxReplayMB` covers at least two checkpoint triggers: it must be at least 256 and at least twice the effective `maxLogMB`. Otherwise it refuses to start, whether the key is set or not, and the error gives the values and two ways out, for example:

```
store.crashRecovery.maxReplayMB must cover at least two checkpoint triggers of store.crashRecovery.maxLogMB once checkpoints are stopped: maxLogMB is 400, the effective maxReplayMB is 512, the minimum is 800; set store.crashRecovery.maxReplayMB to 800 or more, or set store.crashRecovery.maxLogMB to 256 or less
```

A server whose `maxLogMB` is set above 256 must therefore set `maxReplayMB` too before upgrading, or it refuses to start.

```yaml
store:
  crashRecovery:
    enabled: true
    maxLogMB: 200
    maxReplayMB: 1024
```

A larger `maxReplayMB` keeps writes going longer once checkpoints are stopped, at the price of a longer replay at the next start; during the replay, the server answers nothing (see Health and readiness). The `HEALTHCHECK` of the image waits 6 minutes before it judges a starting container: with a very large `maxReplayMB` on a slow disk, a replay may last longer than that.

`GET /config` shows the values read from the configuration, not the values applied: a raised `maxLogMB` shows in the `WARN` at startup.

### Environment variables

| Variable | Description |
| -------- | ----------- |
| `ELYSIANDB_ADMIN_PASSWORD` | Password of the `admin` account created at the first start, instead of `admin` (see Default admin password) |
| `ELYSIANDB_PASSWORD` | Password used by `elysiandb backup --url` with `--user` (see Backup and Restore) |
| `ELYSIANDB_PROCS` | An integer above `0` replaces the number of usable CPUs. By default it is the number of CPUs the process may run on (its CPU affinity); the CPU quota of a container does not lower it. It sizes the heavy lane (`api.query.workers: 0`), the automatic number of HTTP workers (`server.http.workers: auto`), the lane of expensive hooks and the hook workers, and is the base of `cpu_percent` and `usable_cpus` |
| `NO_COLOR` | Turns off the colors of the text logs (see Logging) |

### Overload and timeouts

A request that must check many documents one by one (a filter that no index answers exactly, a search, a filter through references) runs in the heavy lane, which runs `api.query.workers` of them at a time. The others wait in a queue of at most `api.query.maxQueued` requests, for at most `api.query.queueTimeoutMs`; past either limit the request is answered `503` `{"error":"server busy"}` with `Retry-After: 1`, so that a burst does not leave minutes of work behind it. `ctx.query` calls and internal reads are never refused by this queue: they wait for a slot, within their own time limits.

ElysianDB stops the work of a request as soon as its client has closed the connection (`api.query.cancelOnDisconnect`): the documents it was checking, its queued place in the heavy lane and its remaining hooks. Such a request is counted in `abandoned_rps` and logged with status `499`. A client that closes only its sending side while it waits for the answer is seen as gone, as with most HTTP servers; set `cancelOnDisconnect: false` for such clients. Behind a reverse proxy, keep the proxy's default of closing the upstream connection when its client leaves (`proxy_ignore_client_abort off` in nginx).

`api.hooks.timeoutMs` bounds each hook run, including the `ctx.query` calls it makes: a `ctx.query` that would wait longer is stopped with the script, which leaves the document as it was and logs `hook script stopped after …`. Only the first computation of a view (see Hooks at Scale) is not counted: it is bounded by `api.query.queueTimeoutMs`, then the page is answered `503` `server busy`. `api.hooks.requestBudgetMs` bounds the hook time of a request, and `api.query.timeoutMs` the whole request.

Hooks whose runs take more than a few milliseconds on average (a `ctx.query` over a large entity, for example) run in a lane of their own, three eighths of the threads wide, whose queue holds 32 requests per slot unless `api.query.maxQueued` is set, a request counting once however many of its documents are waiting: they never take the slots of heavy queries, and only a page whose hooks cannot get a slot within `api.query.queueTimeoutMs` is answered `503` `server busy`. Aggregation loops computed on views (see Hooks at Scale) are not expensive and do not wait in this lane, except for a first computation over more than 16,384 documents.

With an explicit memory budget, a request also reserves the memory it works with (see Memory budget below). A request that would need more than half of the share of requests, or that cannot get its memory within `api.query.queueTimeoutMs`, is answered `503` `server busy` as well.

Entity lists (`GET /api/{entity}`), `POST /api/query` and reads by id on an entity with a `post_read` hook are admitted before they run: at most H of them run at a time, H being the slots of the heavy lane plus the slots of the lane of expensive hooks plus one, and at most three quarters of the HTTP workers, counting no more than 32 of them. The others wait for their admission in a queue of their own, in arrival order, without holding an HTTP worker, within `server.http.queueTimeoutMs`, the wait for a worker included; past it, the request is answered `503` `{"error":"server busy"}` with `Retry-After: 1`. The same answer comes at once when the queue already holds 64 requests per admission place or 64 MB of request buffers, and, when every place is taken, for a request sent with `Expect: 100-continue` or with a chunked body. These answers keep the connection open, and count in `http_5xx_rps` and `heavy_rejected_rps`. Admission never changes the answer of a request that would not have run: one answered from the cache, unauthorized or malformed. Other requests, `/health` and `/ready` included, never wait for admission.

Requests wait for an HTTP worker in a queue. Writes have their own queues. At most three quarters of the workers run writes at the same time, and at most half of them run the longest writes, such as imports and migrations. When the oldest request of one of these queues has waited more than 200 ms for a whole second, new requests for that queue are answered at once `503` `{"error":"server busy"}` with `Retry-After: 1`, and their connection is closed, before `server.http.queueTimeoutMs`. These refusals stop as soon as the oldest request still waiting has waited 200 ms or less, or the queue is empty. An overload that comes back less than 5 seconds after the last one is refused at once. The same answer comes when the queue already holds 64 requests per HTTP worker and its oldest request has waited more than 100 ms, and for a request that waited longer than `server.http.queueTimeoutMs`; with `-1`, only this limit applies. The 200 ms rule does not apply to the longest writes: they wait their turn. `server.http.queueTimeoutMs` applies to them only when as many of them as there are workers are already running or waiting. A request already received behind a write on the same connection is not refused for its wait for an HTTP worker when the answer of that write is sent at once. `GET` and `HEAD` requests without a body to `/health` and `/ready`, and TCP commands, are never refused this way. The first refusal of an overload logs one warning, `http requests shed, worker queue overloaded`, with `queued` (the requests waiting) and `oldest_wait_ms`; the next warning comes only after 5 calm seconds. Connections refused because too many are open log `http connection limit reached`, at most once a minute. These answers, and the `503` `too many connections` refusals, count in `http_rps` and `http_5xx_rps`.

At most three exports, backups and restores run at the same time, all together. Another one is answered `503` `{"error":"server busy"}` with `Retry-After: 1`, and so is a large list when too many large responses are already being sent. While a restore checks its archive or replaces the data, another restore is still answered `409`. A client that stops reading a response for 30 seconds may be disconnected. An export, or a large list, is sent in parts and can be cut sooner, when one part takes longer than `server.http.writeTimeoutSeconds` (3 seconds by default): raise it for slow clients. For a backup, the limit is 10 minutes. When too many responses are already waiting for slow clients, a response that cannot be sent at once can be cut before its end, even if its client reads at a normal speed: the server closes the connection and logs a `WARN` `response cut`, at most once a minute per route. Responses of 64 KiB or less to authenticated clients, or to every client when authentication is disabled, have a reserve of their own. If the request was a write, it may have been applied: read the data back before you send it again. The limits on waiting responses do not count the memory that the operating system keeps for each connection.

Recommended values for clients that give up after 10 seconds:

```yaml
api:
  query:
    timeoutMs: 8000         # below the client timeout, so that ElysianDB answers before the client leaves
  hooks:
    timeoutMs: 2000
    requestBudgetMs: 3000
```

and, with nginx in front, `proxy_read_timeout` above `api.query.timeoutMs` (for example `15s`). The defaults of `maxQueued`, `queueTimeoutMs` and `cancelOnDisconnect` suit most loads; the series `heavy_waiting`, `heavy_wait_p95_ms`, `heavy_rejected_rps` and `abandoned_rps` show whether they do.

Keys that ElysianDB does not know are ignored, and a warning listing them is printed at startup (for example `field authentication not found in type configuration.Config` when `authentication:` is written at the root instead of under `security:`).

When the configuration file cannot be read or is invalid, ElysianDB logs the reason and exits with code `1`.

---

## Logging

ElysianDB writes its logs to the standard output, one line per event, as soon as they happen. Each line has a time, a level, a fixed message and attributes. `component` tells which part of ElysianDB wrote it: `boot`, `storage`, `recovery`, `http`, `tcp`, `security`, `audit`, `hook`, `cache`, `acl` or `api`.

```text
time=2026-11-01T12:00:00.123+01:00 level=INFO msg="storage loaded" component=storage folder=/data kv_keys=120394 kv_keys_with_ttl=812 documents=48211 duration_ms=412
time=2026-11-01T12:03:12.874+01:00 level=ERROR msg="request failed" component=http method=GET route=/api/{entity} status=500 request_id=7f3c9a-1 user=alice err="..."
```

With `log.format: json`, each line is a JSON object with the same fields. Colors are only used when the output is a terminal, and never when `NO_COLOR` is set.

At the default `info` level, the number of lines does not depend on the traffic: about ten lines at startup, three at shutdown, then only what changes, goes wrong or is done by an admin.

| Level   | Meaning | Examples |
| ------- | ------- | -------- |
| `error` | ElysianDB failed to do its job | `500` answers, handler panics, failed flushes and recovery log writes |
| `warn`  | Handled, but abnormal or risky | recovery log replayed after an unclean shutdown, default admin password, authentication off on a public address, failed logins, `401` and `403` answers, slow requests, hook script errors |
| `info`  | Lifecycle and admin actions | configuration and storage loaded, listening addresses, shutdown, admin actions (component `audit`) |
| `debug` | Investigation | other `4xx` answers, TCP connections, flushes, cache, hook timings |

Errors that can repeat (failed flushes, recovery log writes, failed logins and `401` per address, hook script errors per hook, slow requests per route) are logged once per minute at most; the next line carries a `suppressed` attribute with the number of lines left out.

Admin actions are logged at `info` with `component=audit`, the `actor`, the `source` (`http` or `tcp`) and the remote address: user, ACL, hook and schema changes, entity type creation and destruction, store reset, manual flush, import, migration, backup, restore and log level changes. The `elysiandb` commands print their own result and do not add log lines.

Every HTTP answer carries an `X-Request-Id` header. ElysianDB keeps the value sent by the client when it is 1 to 64 letters, digits, `-`, `_` or `.`, and generates one otherwise. Log lines about a request carry it as `request_id`.

Logs never contain passwords, tokens, session IDs, the `Authorization` header, document bodies or KV values.

## Monitoring

When `adminui.enabled` is true, the Admin UI home page is a dashboard of the instance: status and active problems, traffic, latency, errors, data and persistence, recent problems and admin actions. The Monitoring page shows charts over 15 minutes, 1 hour or 24 hours, and the Logs page lists the last `log.bufferLines` log lines with filters and a live tail. Pages refresh by themselves and stop while the browser tab is hidden.

Metrics and the last log lines are kept in memory: a restart clears them.

The same data is served by admin endpoints, which take the same credentials as `/config`:

| Endpoint | Returns |
| -------- | ------- |
| `GET /monitoring/overview` | Instance, status and problems, traffic, data, persistence, runtime, connections and log counters |
| `GET /monitoring/series?range=15m\|1h\|24h&since=<unix ms>` | Time series with one point per second (`15m`), 10 seconds (`1h`) or minute (`24h`). With `since`, only newer points |
| `GET /monitoring/details` | Top routes, hook statistics, documents per entity type, and the indexes of each entity type: form (`ordered`, `bitmap`, `composite`, `sort`, `search`, `references`), origin (`query`, `hook`, `advisor`), whether a hook keeps it (`pinned`), state (`ready`, `building` or `released`), entries, size on disk, uses and last use |
| `GET /monitoring/logs?level=&component=&q=&user=&request_id=&since=&until=&before=&after=&limit=` | Log lines, newest first. `404` when `log.bufferLines` is `0` |
| `GET /monitoring/logs/download?...` | The same lines as an NDJSON file |
| `GET /monitoring/logs/level`, `PUT /monitoring/logs/level` | The current log level; `{"level": "debug", "minutes": 15}` changes it for 1 to 1440 minutes, then it goes back to `log.level` by itself |

These endpoints live under `/monitoring` rather than `/api` so that they never hide an entity type named `logs` or `monitoring`.

The status is `healthy`, `warning` or `critical`, with these problems:

| Code | Severity | Condition |
| ---- | -------- | --------- |
| `flush_failing` | critical | The last checkpoint failed |
| `checkpoints_stopped` | critical | Pages could not be synchronized to disk after 3 attempts: checkpoints are stopped until a restart, and writes may be refused (see Stopped checkpoints) |
| `recovery_write_failing` | critical | A log write failed in the last 5 minutes, for example on a full disk. The write in progress is answered with an error and the next ones are refused until the log write succeeds: no change is acknowledged before it is in the log. Keep the server running while it is raised (see Degraded cases) |
| `error_rate_high` | warning | More than 1 % of at least 20 HTTP requests answered `5xx` over 5 minutes |
| `latency_high` | warning | p95 above `log.slowRequestMs` over 5 minutes |
| `hook_failing` | warning | A hook script failed in the last 5 minutes |
| `auth_failures` | warning | More than 20 failed logins or `401` in a minute from one address |
| `index_backlog` | warning | Indexes have been building for more than a minute |
| `old_transaction` | warning | A transaction has been open for more than 10 minutes |
| `default_admin_password` | warning | `admin`/`admin` still works |
| `auth_disabled_public` | warning | Authentication is off on a non-loopback address |
| `unclean_shutdown` | info | The log was replayed at startup, after a crash or a `kill -9` (shown for one hour) |

With `monitoring.prometheus.enabled: true`, `GET /metrics` serves the counters, gauges and latency histograms in the Prometheus text format, for example `elysiandb_http_requests_total{status_class="5xx"}`, `elysiandb_http_request_duration_seconds`, `elysiandb_tcp_commands_total{command="GET"}`, `elysiandb_kv_keys` and `elysiandb_entities{entity_type="books"}`. Set `monitoring.prometheus.token` to let Prometheus authenticate with `Authorization: Bearer <token>`, since a scraper cannot log in with a session cookie in `user` mode.

The CPU series are given two ways: `cpu_percent` is a share of all the CPUs the process may use (`usable_cpus`), so 100 % means every usable CPU is busy, and `cpu_cores` is the number of busy CPUs. The engine adds `log_since_checkpoint_bytes`, `log_bytes` (log on disk), `live_bytes` (data the log still holds), `checkpoint_ms`, `checkpoints_stopped` (`1` once checkpoints are stopped until a restart, see Stopped checkpoints), `value_cache_hit_ratio` and `resident_bytes`, the heavy lane adds `heavy_queries_rps`, `heavy_queued_rps` (requests that waited for a slot), `heavy_waiting` (requests waiting now), `heavy_wait_p95_ms`, `heavy_rejected_rps` (answered `503` `server busy`, refused admissions included) and `abandoned_rps` (requests stopped because their client left), and `tcp_auth_p95_ms` is the duration of TCP `AUTH`. Prometheus exports them as `elysiandb_heavy_queries_total`, `elysiandb_heavy_queued_total`, `elysiandb_heavy_rejected_total`, `elysiandb_requests_abandoned_total` and `elysiandb_heavy_waiting`, and the state of the checkpoints as the gauge `elysiandb_checkpoints_stopped` (`0` or `1`). After the first start on a data folder written by an earlier version, `live_bytes` stays at `0` while the server counts that data in the background, and no log segment is removed or compacted until the count is done. The disk space of old data is not freed until then. The log says when the count is done. The log also says when the count fails: old log files are then kept, and the disk can fill up. Before you stop or restart the server, make a backup with `elysiandb backup --url <address of this server>` (see Backup and Restore for the login options): it keeps the archive only if it is complete. Then stop the server, keep a copy of the data folder, and run `elysiandb repair-log --check`. If it finds no damage, start the server again. Otherwise, restore the backup you just made if it succeeded, or else the most recent backup that completed successfully, into an empty folder. Hook statistics give the number of `ctx.query` calls, the rows they read, their cache hits and the time per run spent in them (`avg_query_ms`, the rest of `avg_ms` being the script).

The disk adds `disk_read_bytes_rps` and `disk_write_bytes_rps` (the data folder), `disk_syncs_rps` and `disk_sync_ms` (synchronizations and their average duration), `disk_free_bytes`, `refused_writes_rps` (writes refused for a full or failing disk) and `index_upkeep_bytes` (index changes of large batches waiting to be applied, see Mass inserts). `disk_bytes`, `threads` and `open_fds` give the size of the data folder, the threads of the process and its file descriptors. Backups add `backup_running`, `backup_last_ok` (`1` or `0`, absent before the first backup), `backup_duration_ms`, `backup_bytes` and `backup_age_seconds`, and `startup_ms` is the time from the start of the process until it could serve. Prometheus exports them as `elysiandb_disk_read_bytes_total`, `elysiandb_disk_write_bytes_total`, `elysiandb_disk_syncs_total`, `elysiandb_disk_sync_seconds_total`, `elysiandb_disk_free_bytes`, `elysiandb_refused_writes_total`, `elysiandb_index_upkeep_bytes`, `elysiandb_backups_total{result}`, `elysiandb_backup_running`, `elysiandb_backup_last_ok`, `elysiandb_backup_last_bytes`, `elysiandb_backup_last_duration_seconds`, `elysiandb_backup_age_seconds` and `elysiandb_startup_seconds`.

The path of HTTP requests adds the mean and the p95 of each step a request goes through, for every request that gets an answer, including the `503` `server busy` answers past `server.http.queueTimeoutMs`. `http_read_ms` and `http_read_p95_ms` measure reading the request, from its first bytes until it waits for a worker, plus the rest of its body once a worker has it; the time a kept-alive connection stays idle before the request does not count. `http_worker_wait_ms` and `http_worker_wait_p95_ms` measure the wait for an HTTP worker, `0` for a request sent right behind the previous one on the same connection, which the same worker serves, unless the previous one was a write that waited for the disk without its worker. `http_slot_wait_ms` and `http_slot_wait_p95_ms` measure the wait for admission (see Overload and timeouts) and for a slot of the heavy lane or of the lane of expensive hooks, by the thread that runs the request only: when `post_read` hooks run on helper threads alongside it, the waits of those helpers stay in the handler time. `http_handler_ms` and `http_handler_p95_ms` measure the handler without that wait, and `http_write_ms` and `http_write_p95_ms` writing the answer until its last byte is sent, including the bytes sent later, once the client reads them. The steps follow one another, so their means add up to the mean time a request spends in the server; their p95 do not add up. `http_conns_waiting` (waiting for the bytes of a request), `http_conns_queued` (waiting for a worker or for admission), `http_conns_serving` (run by a worker, or waiting for the disk before its answer) and `http_conns_writing` (an answer still being sent) split the open HTTP connections: they add up to `http_conns`; with short connections, their sum may exceed `http_conns` by a few, counting connections being accepted or closed at the moment of the sample. A `POST /api/restore` that reads its archive from the connection leaves both while it runs, and is not counted in the steps above. `http_accepted_rps` counts the HTTP connections accepted per second, including the ones refused when there are too many. `worker_queued` and `worker_reserved_queued` are the requests waiting in the ordinary and reserved queues of the workers, requests waiting for admission not included, and `worker_busy` the workers running one; TCP commands use the same workers and count in these three series. `sched_delay_p95_ms` and `sched_delay_max_ms` give how late a thread woken every 10 ms wakes up: a high delay while workers are idle points to a pause of the process or of the machine rather than to a lock. `http_accept_cpu_cores` and `http_poller_cpu_cores` give the CPU used by the thread that accepts HTTP connections and by the one that watches open connections, in cores (`0.2` is a fifth of one core); they are measured on Linux and `null` elsewhere. When `http_poller_cpu_cores` comes close to 1, requests also wait in the queue of the kernel before the server reads them, and that wait appears in none of the steps above. These series are not exported to Prometheus.

The memory budget adds `memory_budget_bytes`, `memory_live_bytes` (memory allocated by the process, which the pressure compares with the budget), `memory_pressure` (`0` normal, `1` high, `2` critical), `memory_refused_rps` (requests refused for memory), and one series per share: `value_cache_bytes`, `page_cache_bytes`, `dirty_page_bytes` (pages waiting for a checkpoint), `hook_results_bytes`, `index_build_bytes` and `request_reserved_bytes`. Hooks add `hook_query_hit_ratio` and `hook_output_hit_ratio` (`ctx.query` results and hook results reused or brought up to date without reading the entity again) and `hook_fold_hit_ratio` (aggregation loops answered without going through the whole view), and indexes `index_count` and `index_bytes`. `allocated_bytes` is the memory allocated by the process now, `total_bytes` the peak of its resident memory since it started, which never goes down, even after memory is given back to the system, and `held_bytes` its resident memory now, which the pressure also follows. The Admin UI shows them in the Memory budget section of the System tab, the Hooks tab and the Indexes section of the Data tab, which lists every index.

`GET /stats` and `stats.enabled` work as before. `total_requests` counts every HTTP request and every TCP command, `keys_count` counts the KV keys, and `expiration_keys_count` the KV keys with a TTL.

### Health and readiness

`GET /health` and `GET /ready` never require credentials, in every authentication mode.

* `GET /health` tells whether the process is alive: `503` with an empty body while it starts, then `200`. It stays at `200` during a full disk, a failing log disk and stopped checkpoints.
* `GET /ready` tells whether traffic can be sent to the instance now. It answers `200` `{"status":"ready"}`, or `503` `{"status":"not ready"}` while the instance starts, while the views kept by hooks are not computed yet, while the memory pressure is critical (`memory_pressure` `2`) and once the shutdown has begun.

Use them as follows:

* the Docker `HEALTHCHECK` and the Kubernetes `startupProbe` and `livenessProbe`: `/health`;
* load balancers and the Kubernetes `readinessProbe`: `/ready` (with a small memory budget, see Memory budget). A load balancer never uses `/health`;
* supervision and alerts: `/monitoring/overview`, `/metrics` and the critical problems.

While the log is replayed at startup, the HTTP server is not listening yet: neither route answers, and a probe gets a refused connection rather than a `503`. The replay lasts as long as the log written since the last checkpoint (see Crash recovery limits). The `HEALTHCHECK` of the image gives a container 6 minutes (`--start-period=6m`) before failed probes count; give a Kubernetes `startupProbe` the same room.

| State | `/health` | `/ready` |
|---|---|---|
| Log replay at startup | no answer | no answer |
| Hook views computed for the first time | `503` | `503` |
| Normal | `200` | `200` |
| Critical memory pressure | `200` | `503` |
| Full disk, failing log disk | `200` | `200` |
| Stopped checkpoints | `200` | `200`, with the critical problem `checkpoints_stopped` |
| Shutdown | `200` | `503` |

---

## REST API

ElysianDB automatically exposes REST endpoints per entity. Entities are inferred from the URL.
`X-Elysian-Version` is sent on responses to requests that passed authentication, and on every API response when authentication is disabled. `/health`, `/ready`, `/api/security/login`, and `/metrics` when it is read with the Prometheus token, do not send it. Administrators can read the version from `GET /monitoring/overview`, and from `GET /stats` when `stats.enabled` is set.
For some requests, there is a `X-Elysian-Cache` header with values : `HIT` or `MISS`

### CRUD Operations

| Method   | Endpoint                                  | Description                                                 |
| -------- | ----------------------------------------- | ----------------------------------------------------------- |
| `POST`   | `/api/<entity>/create`                    | Create a new type of entity with schema                     |
| `POST`   | `/api/<entity>`                           | Create one or multiple JSON documents (auto‑ID if missing)  |
| `POST`   | `/api/query`                              | Post a complex query                                        |
| `GET`    | `/api/<entity>`                           | List all documents, supports pagination, sorting, filtering |
| `GET`    | `/api/<entity>/schema`                    | Schema for entity                                           |
| `PUT`    | `/api/<entity>/schema`                    | Update schema for entity                                    |
| `GET`    | `/api/<entity>/<id>`                      | Retrieve document by ID                                     |
| `PUT`    | `/api/<entity>/<id>`                      | Update a single document by ID                              |
| `PUT`    | `/api/<entity>`                           | Update multiple documents (batch update)                    |
| `DELETE` | `/api/<entity>/<id>`                      | Delete document by ID                                       |
| `DELETE` | `/api/<entity>`                           | Delete all documents for an entity                          |
| `GET`    | `/api/export`                             | Dumps the documents of all entities as a JSON object, without accounts and ACLs (see Export and Import below) |
| `POST`   | `/api/import`                             | Replaces entities with the documents of a JSON dump         |
| `GET`    | `/api/backup`                             | Downloads a full backup archive (see Backup and Restore)    |
| `POST`   | `/api/restore`                            | Replaces all the data with a backup archive                 |
| `POST`   | `/api/<entity>/migrate`                   | Run a **migration** across all documents for an entity      |
| `GET`    | `/api/<entity>/count`                     | Counts all documents for an entity                          |
| `GET`    | `/api/<entity>/<id>/exists`               | Verifiy if an entity exists                                 |
| `GET`    | `/api/entity/types`                       | Schemas of all entity types (see below)                     |
| `GET`    | `/api/entity/types/name`                  | Names of all entity types                                   |
| `GET`    | `/api/security/user`                      | List all of the users                                       |
| `GET`    | `/api/security/user/<user_name>`          | Retrieve a user                                             |
| `POST`   | `/api/security/user`                      | Create a user                                               |
| `PUT`    | `/api/security/user/<user_name>/password` | Change a user's password                                    |
| `PUT`    | `/api/security/user/<user_name>/role`.    | Change a user's role                                        |
| `DELETE` | `/api/security/user/<user_name>`          | Delete a user                                               |
| `POST`   | `/api/security/login`                     | Log in as a user                                            |
| `POST`   | `/api/security/logout`                    | Log out as a user                                           |
| `GET`    | `/api/security/me`                        | Current authenticated user                                  |
| `GET`    | `/api/acl/<user_name>/<entity>`           | Retrieve ACL for username and entity type                   |
| `GET`    | `/api/acl/<user_name>`                    | Retrieve ACL for username and all entity types              |
| `PUT`    | `/api/acl/<user_name>/<entity>`           | Update ACL for username and entity type                     |
| `PUT`    | `/api/acl/<user_name>/<entity>/default`   | restore default ACL for username and entity type            |

A document that cannot be read has no known owner: only `delete` allows deleting it, `owning_delete` does not.

A redirect only adds or removes `/` at the start or the end of an address, and `DELETE` is never redirected. An address that differs in letter case, in `.` or `..` segments, in repeated `/` in the middle, or in the way characters are encoded is not corrected: it answers `404` or `405`, unless it matches another address of the API. Send the exact address given in this documentation.

| Sent                        | Answer | Send instead                                                                          |
| --------------------------- | ------ | ------------------------------------------------------------------------------------- |
| `GET /HEALTH`               | `404`  | `/health`                                                                             |
| `GET /./health`             | `404`  | `/health`                                                                             |
| `POST /api/author/../book`  | `404`  | `/api/book`                                                                           |
| `GET /api//book/1`          | `404`  | `/api/book/1`                                                                         |
| `POST /api//book`           | `405`  | `/api/book`                                                                           |
| `PUT //kv/a(1)`             | `404`  | `/kv/a(1)`, without the extra `/`                                                     |
| `GET /api/author/a%40b.c/`  | `404`  | `/api/author/a@b.c`: send `$`, `&`, `+`, `,`, `:`, `;`, `=` and `@` without `%`       |
| `GET /api/book/caf%c3%a9/`  | `404`  | `/api/book/caf%C3%A9`: uppercase hexadecimal digits, without the extra `/`            |

Check a value that comes from a user before you put it in an address. Most clients resolve `.` and `..` before they send the request, and ElysianDB reads the entity and the `id` of an address without decoding them. Accept only ASCII letters, digits, `-`, `_` and `.`, and refuse an empty value, `.` and `..`. For an `id`, also refuse `count` and `schema`. These characters need no encoding. `@` and `:` also work when they are sent as they are, not as `%40` and `%3A`. Take the entity from a fixed list in your application, never from a user, and do not give an entity the name of a route, such as `query` or `tx`. This check does not replace access control: your application must still check that the user may use this document.

To read a document with any other `id`, send `POST /api/query` with `"filters": {"id": {"eq": "<id>"}}` next to `"entity"`. `eq` is not an exact comparison: it ignores case, compares dates as dates, and reads `*` as any text, so `*` alone returns every document. Write `\` before each `*` and each `\` of the value, then keep only the document whose `id` is exactly the one you want. Build the body with a JSON library, not by joining strings: it writes each `\` as `\\` for you.

The same check is safe for a KV key, which must not be `mget` either. `GET` and `DELETE` decode the key and treat a key with `*` or `?` as a pattern, while `PUT` stores it as it is written.

A `DELETE` request whose address contains `#` answers `404` and deletes nothing.

A `DELETE` request must use the exact address. For example, `DELETE /api/<entity>/`, with a trailing slash, answers `404` and deletes nothing. If your base URL ends with `/`, remove it: `//api/<entity>/<id>` also answers `404`.

When a document is created without an `id`, including a nested sub-entity, the server generates a UUID v7 (RFC 9562, 36 lowercase characters). It starts with its creation time, so generated ids sort roughly by creation date, but that order is not guaranteed, and in an entity that holds older UUID v4 ids, sorting by id interleaves old and new ids.

### Entity Types

`GET /api/entity/types/name` returns the names of the entity types:

```json
{ "entities": ["article", "book"] }
```

`GET /api/entity/types` returns their schemas. Each entry of `entities` is the schema of one entity type, **encoded as a JSON string** (decode each entry with `JSON.parse`):

```json
{ "entities": ["{\"_manual\":true,\"fields\":{\"title\":{\"name\":\"title\",\"required\":true,\"type\":\"string\"}},\"id\":\"book\"}"] }
```

Core entity types (`_elysiandb_core_*`, which hold users, ACLs, hooks and schemas) are not listed.

### Core Entities

The `_elysiandb_core_*` entity types (users with their password hashes, ACLs, hooks and schemas) are managed by ElysianDB itself. They cannot be read or written through the generic routes (`/api/<entity>...`, `POST /api/query` and the transaction routes), whatever the authentication mode: these requests return `403`. Use the dedicated endpoints instead (User Management, ACL and Hooks APIs).

The same applies to nested objects: a create, update, migration or transactional write whose payload contains `"@entity": "_elysiandb_core_..."` at any depth is rejected with `403`, and `includes` never resolve a link to a core entity.

### Names and Keys

Entity names and KV keys must be valid UTF-8. `POST /api/<entity>`, `POST /api/<entity>/create`, transactional creates, `PUT /api/acl/{user_name}/{entity}` (with or without `/default`) and `POST /api/hook/{entity}` answer `400 {"error":"invalid entity name: it must be valid UTF-8"}` to another name, and so do the other writes when no entity has that name. `PUT /kv/{key}` answers `400 {"error":"invalid key: it must be valid UTF-8"}` to a new key of this kind. An entity or a key that already has such a name can still be read, updated and deleted, and the ACLs of such an entity can still be read. The router does not decode `%XX` in an entity name: `/api/a%FF` addresses the entity named `a%FF`.

### Partial Updates

`PUT /api/<entity>/<id>` and `PUT /api/<entity>` merge the body into the stored document: fields absent from the body keep their stored value. To unset a field, send it with `null`; the field is then stored as `null`, which filters treat like a missing field.

Only top-level fields are merged: a nested object in the body replaces the stored one. With `{"address": {"city": "Paris", "zip": "75001"}}` stored, sending `{"address": {"city": "Lyon"}}` leaves `{"address": {"city": "Lyon"}}`.

A field sent with the value already stored is not written again, and neither are the nested documents it holds. Access rights and the schema of the updated document are still checked on the whole body. A document can hold a full copy of a linked document, for example inside a list. The next update of this document replaces the copy with a link when the linked document can be read, even when the copy holds other values: the linked document is the reference. The other values of the copy are not kept. The copy is kept as it is when it has no `id`, when its linked document cannot be read, or when this is true of a copy inside it. To compare them first, make a backup before you update ElysianDB, and read these documents without `includes`. A plain link (`@entity` and `id` only) inside a copy holds no data and does not keep it. To remove a kept copy, replace the field with a plain link or with `null`; for a list, send the whole list with plain links. Plain links are the recommended form.

When one element of a list changes, the whole list is written again, including the nested documents it holds, with the values you send. The same can happen when the same full document is sent twice, for example by an automatic retry. A `POST` with an existing `id` always writes them. To avoid this, send only the fields you change, and plain links (`@entity` and `id`) inside lists.

For example, `PUT /api/team/t1` with this body sets the members of a team and writes none of the linked documents:

```json
{ "members": [{ "@entity": "person", "id": "p1" }, { "@entity": "person", "id": "p2" }] }
```

An update never creates a document. The target is checked before schema validation and ACLs:

* `PUT /api/<entity>/<id>` on a missing document returns `404 {"error":"entity not found"}`.
* `PUT /api/<entity>` returns `404` with the ids that do not exist, and applies none of the updates: `{"error":"entity not found","ids":["nope"]}`.
* `PUT /api/<entity>` needs a non-empty text `id` in every element (`""`, `null` and an `id` that is not a text count as a missing `id`). Otherwise it returns `400` with the position of the first element without one, counted from 0, and applies none of the updates: `{"error":"missing id","index":1}`. The `404` above, the schema of the other items and the access rights are checked first: without the right to update every document of the entity, a list with such an item gets `403`.

### Creating a List of Documents

`POST /api/<entity>` with a JSON array is all or nothing: when one item is rejected, no item of the list is written. If one item is invalid, the response is `400` with one list of errors per item, in the same order as the request (`[]` for valid items):

```json
[[], [{ "Field": "a", "Message": "expected type string but got number" }]]
```

A POST with the id of an existing document replaces the whole document. A nested document with `@entity` is merged into the stored one instead.

The write errors below apply to a list as a whole: none of its items is written or, in the case described under the table, all of them are applied.

### Write errors

A document write (`POST`, `PUT` or `DELETE` under `/api/<entity>`, or `POST /api/import`) can also be refused with one of these answers:

| Status | Body | When | What is written |
| ------ | ---- | ---- | --------------- |
| `503` | `{"error":"server shutting down"}`, with `Retry-After: 1` | The server shuts down | Nothing of the request, except as said below |
| `500` | `{"error":"cannot encode the document"}` | A document of the request cannot be encoded | Nothing of the request |
| `500` | `{"error":"Error processing request"}` | A stored document or schema needed by the write cannot be read; the log names it | Nothing of the request. An import checks the schemas and the nested documents it updates before it erases anything, so one that cannot be read then changes nothing; a read that starts failing during the import can leave it partial |
| `507` | `{"error":"entity cannot hold more documents"}`, without `Retry-After` | A document is created in an entity that has no sequence numbers left | Nothing of the request. Updates of the existing documents of that entity still work |
| `503` | `{"error":"storage write failed"}`, with `Retry-After: 30` | Checkpoints are stopped and one of their bounds is reached (see Stopped checkpoints), or a disk error on the log lasts (see Degraded cases). Deletions are refused as well | Nothing of the request, except as said below |

**A `503` or a `507` does not always mean that nothing changed.** With crash recovery on, or `store.durability: fsync`, a write is applied first, then written to the log, and answered once the log has it. If writing the log fails and still fails after 2 seconds of retries, the answer is `503` `storage write failed` or `507` `disk full` (see Degraded cases); if the server shuts down during those retries, it is `503` `server shutting down`. The write has then been applied: reads already return it, and it may or may not still be there after a restart (the server keeps trying to write it while it runs). The answer is the same as for a write refused before being applied, so read the data back before concluding that it failed or sending it again: a `POST` without an `id` sent twice can create two documents.

An import replaces the documents of each collection it contains. If it fails, or if the server stops before it ends, the previous documents of a collection may be lost: make a backup first.

An import is not all or nothing: each entity of the dump is written in batches of 1,000 documents, each batch on its own. The previous documents of an entity are deleted by the same write as the first batch that has a document to write. If that write is refused before being applied, nothing of the entity is replaced: it keeps its previous documents. If it fails with `503`, or with `507` `disk full`, it may still have been applied (see Write errors): the entity then holds the first batch only. Once it is written, the previous documents are gone: if a later batch is refused, or if the server stops before the end, the entity holds only the batches already written, and nothing marks it as incomplete. If no document of an entity is valid, the entity keeps its previous documents and all of its documents are rejected. An entity with an empty list in the dump is emptied.

An import refused with one of these answers can leave entities replaced or partly replaced, and the answer gives the first error met. When the disk is full, a write fails, or the storage is closed for the shutdown, the import stops: the entities written before stay replaced, the entity in progress can be left partly written, and the next ones are left as they were. Any other refusal skips its batch, or its whole entity when it is the first batch, and the import goes on with the other batches and entities. When part of the dump may already have been written, the answer also holds `"warning": "the import may be partial"`. Each batch is a write of its own, and so is the erase of an entity with an empty list: one that failed with `503`, or with `507` `disk full`, may already have been applied. Run the import again once the cause is gone.

A full disk and a failing log disk refuse writes as well (see Degraded cases). Deletions are served while free space is under `store.minFreeDiskMB`, and refused during a disk error on the log. Stopped checkpoints that reach one of their bounds refuse both writes and deletions: `DELETE` under `/api/` and `/kv/` gets the same `503` as a write, and TCP answers `ERR` to `SET`, `DEL` and `RESET` (see Stopped checkpoints).

### Export and Import

`GET /api/export` returns the documents of every entity type as `{ "<entity>": [ <document>, ... ] }`, hooks (`_elysiandb_core_hook`) included. It also returns the documents of an entity that is missing from the list of entity types, and names it in a `WARN`; an import adds it to the list. `POST /api/import` takes the same format. Its body is limited by `api.import.maxBodyMB`, by default the 4 MB of `server.http.maxRequestBodyMB`: a larger dump is answered `400` with the plain-text body `request body too large`, and nothing is written.

A document stored as `null` is left out of the export. An export started while a restore or an import is running can hold part of the data. Only import a file that was received in full.

If a document cannot be read, the export stops there: the connection is closed before the end of the response, even when the status was already `200`. Check that the download completed (`curl` exits with a non-zero code) and discard the partial file. The log names the entity and, when it is known, the document. Only the first one is named: export again until it completes.
For a hook, delete it with `DELETE /api/hook/<entity>/<id>`, then create it again with the same `id`.

An export keeps the log and page files of its instant until it ends. On an almost full disk, a very long export can therefore cause writes to be refused with `507`. Stopping it frees that space a few minutes later, once no other export or backup is running.

**Export and import are not a backup.** They exchange documents, and never include:

* accounts (`_elysiandb_core_user`) and ACLs (`_elysiandb_core_acl`): a password hash can only be verified with the `users.key` of the instance that made it, so accounts can only move with a backup archive, which holds both
* schemas, entity types without documents, and KV keys

To save or move accounts, ACLs or a whole instance, use Backup and Restore below.

Dumps made with ElysianDB 0.2.1 and earlier contain accounts and ACLs. `POST /api/import` ignores these two entities, so the accounts and ACLs of the instance are never changed by an import, and lists them in its answer:

```json
{
  "status": "import completed",
  "ignored": ["_elysiandb_core_acl", "_elysiandb_core_user"],
  "message": "accounts and ACLs are not imported, use a backup and restore to move them"
}
```

Other core entities (`_elysiandb_core_*`) found in a dump, hooks excepted, are skipped without being listed. A document that references a core entity (`"@entity": "_elysiandb_core_..."`) rejects the whole import with `403`, as with `POST /api/<entity>`, and nothing is written.

The other entities of the dump are imported as usual. Every document is checked before anything is written. A document that does not match a manual schema rejects the whole import with `400`, and nothing is written:

```json
{
  "error": "invalid documents, nothing was imported",
  "rejected": [
    { "entity": "book", "index": 1, "id": "ko", "errors": [{ "Field": "title", "Message": "required field missing" }] }
  ]
}
```

`index` is the position of the document in its list. Inferred schemas do not reject documents, so a dump keeps documents whose fields have different types.

A `null` document in the list of an entity rejects the whole import with `400` `{"error":"cannot write a null document"}`, and nothing is written.

The whole import is also rejected with `400`, and nothing is written, when an entity name is empty or is not valid Unicode, when an entity appears twice in the dump, or when an entity is `null` instead of a list: send `[]` to empty an entity. It is rejected in the same way as for a manual schema, with the documents listed in `rejected`, when an entity lists the same `id` twice. An entity whose name is empty or is not valid Unicode has to be removed from the file before it is imported.

When a document is both listed and nested in the same dump, the listed document is kept as is and the nested copy becomes a link to it. The values of the copy are not imported, even for a field that the listed document does not have. The copy is kept instead when it holds, at any depth, a nested document that is missing from the list of its entity while the dump holds that entity, or one placed in a list inside a list and missing from the dump. It is also kept when it nests more than 32 documents one inside another. A kept copy stays as it is, so that no data is lost, it is listed in `kept_copies`, and nothing inside it is created. A document nested in a copy that becomes a link is still imported when the dump does not hold its entity. When the dump does not hold the entity of a nested document, that document is created or updated. When the dump does not hold the entity of a nested document and the document appears several times with different values, only one value is kept for each field. To choose it, list the document in its own entity, with every other document of that entity that must be kept: the import replaces the documents of an entity that the dump holds. When only one value is kept, `kept_copies` can still list a copy that a later value replaced.

When the dump contains the entity of a nested document but not the document itself, the nested document is not created: it is kept as it is, inside the document that holds it, and listed in `kept_copies`:

```json
{
  "status": "import completed",
  "kept_copies": [
    { "entity": "book", "id": "b1", "field": "authors.2", "target": { "entity": "author", "id": "a9" } }
  ],
  "kept_copies_total": 1
}
```

A kept document that is missing from its entity can be read only through the document that holds it: `GET /api/author/a9` answers `404`. Each entry gives the document that holds the copy (`entity`, `id`), the place of the copy in it (`field`, where `authors.2` is the third item of the list `authors`) and `target`, the entity of the nested document with its `id` when it has one. When `target` is in the list of its entity, the copy was kept because of the documents nested inside it. `kept_copies` holds 100 entries at most, `kept_copies_total` gives the number of all kept copies, and the texts of the entries are cut at 200 characters. Both are absent when nothing was kept. An import that stops on an error can answer without them.

A plain link elsewhere in the dump to a document that only stayed inside a kept copy leads nowhere, unless that document is already stored and the dump does not hold its entity.

To create such a document, add it to the list of its own entity. Nothing nested inside a kept document is created either. A later update of another field leaves it as it is, or, when it has an `id`, replaces it with a link under the same conditions as any update. A document that was deleted stays visible where a copy of it remains: to remove it, replace the field with plain links or with `null`. The import does create such documents when their whole entity was destroyed before the export, since the dump no longer contains it.

A nested document that the import creates or updates is checked against the manual schema of its entity. If it does not match, the whole import is rejected with `400` and nothing is written: `rejected` gives the document of the dump that holds it, `Field` the place of the value, and `Message` names the entity of the nested document.

Then, for each entity present in the dump:

* the documents of that entity are replaced: documents that are not in the dump are deleted, then every listed document is written as it appears in the dump
* the owner field `_elysiandb_core_username` is kept when the dump contains it; a document without it has no owner
* the API cache of the entity is cleared

Entities absent from the dump are left untouched. ACLs are then created for users and entity types that have none.

## Backup and Restore

A backup is a `tar.gz` archive that holds everything needed to rebuild an instance: the key that verifies password hashes, every schema, every document, core entities included (users, ACLs and hooks), entity types without documents, and the KV keys.

It is the only way to save or move accounts and ACLs. A password hash is made with the `users.key` of the instance, and can only be verified with that key: the archive is the only file that holds both. `GET /api/export` leaves accounts and ACLs out, and `POST /api/import` ignores them.

### Commands

Over HTTP, both routes need an admin (see Admin-only routes):

```bash
curl -b cookies -OJ http://localhost:8089/api/backup
curl -b cookies --data-binary @elysiandb-backup-20261101T091400Z.tar.gz http://localhost:8089/api/restore
```

`GET /api/backup` answers `application/gzip` with `Content-Disposition: attachment; filename="elysiandb-backup-20261101T091400Z.tar.gz"`. `POST /api/restore` takes the archive as the request body, or as the file of a `multipart/form-data` upload. Any file name is accepted: the date, version and content of an archive come from its manifest, never from its name.

From the command line, on a running server, through its address. The password comes from `ELYSIANDB_PASSWORD`, or use `--token` with a token of the instance:

```bash
ELYSIANDB_PASSWORD=... elysiandb backup --url http://localhost:8089 --user admin --output /backups
```

The command needs no configuration and no access to the data folder. It writes a temporary file in the folder, syncs it, checks it as a restore would (`--no-verify` skips this check), then gives it its final name, so that a file with the final name is always a whole archive. Before and after the download, the command reads `GET /api/entity/types/name` and warns about the entities that have documents in the archive but are in neither list. Internal collections (`_elysiandb_core_*`) are not checked. A server that does not answer this request can add up to 20 seconds; the command then says that the list was not checked.

From the command line, while ElysianDB is stopped. A command cannot open a data folder that a running server holds:

```bash
elysiandb backup --output /backups
elysiandb restore /backups/elysiandb-backup-20261101T091400Z.tar.gz
```

`backup` writes `<folder>/elysiandb-backup-<date>.tar.gz` (the current folder without `--output`) and refuses to overwrite an existing file. `restore` checks the archive, then asks for a typed `yes`; `--force` skips the question. `--skip-unreadable` leaves out the documents that cannot be read (see Documents that cannot be read). `backup` exits with code `0` after a complete archive, `1` when it writes none and `3` after an incomplete one. Both use the configuration given with `--config`, before the command: `elysiandb --config elysian.yaml backup`.

Periodic backups are off by default. With `store.backup.folder` and `store.backup.everyMinutes` set, a running server writes an archive to the folder at that period and keeps the last `store.backup.keep` ones. An archive dated after the one just written, left by a clock that went back, is kept and not counted: a `WARN` gives the number of these archives and the newest one, and you can delete them by hand.

### Hot backup

A backup of a running server does not stop it, and blocks writes for a few milliseconds at most, the time to note where every entity stands:

* the archive holds every write confirmed before the backup started, and nothing written after this instant;
* a transaction is either whole in the archive or not there at all;
* the entities and the KV keys are those of the same instant.

Writes go on during the backup, which reads the data as it was at that instant. The archive is sent as it is produced, nothing is prepared on disk or in memory first, and the response has no `Content-Length`. The manifest comes first in the archive and holds the checksum of every file, so the data is read twice: once for the checksums, during which the response only carries keep-alive blocks of the compressed stream, and once to send it. A client that stops reading for more than 10 minutes loses the backup, and an archive cut short is refused at restore.

The reads go through the disk at a limited rate, at the lowest disk and CPU priority on Linux, and do not enter the caches, so requests keep their memory. Backups of a large instance can therefore take long: the 3-second limit of `server.http.writeTimeoutSeconds` does not apply to this route.

**Disk space.** On the server, a backup needs no temporary file. It only keeps the log and page segments of its instant until it ends, even when compaction retires them: the additional space is at most what is rewritten during the backup. The destination needs the size of the archive.

### Backup procedure

1. Back up without stopping anything, from another machine or a mounted folder, and check the exit code:
   `ELYSIANDB_PASSWORD=... elysiandb backup --url http://<host>:8089 --user admin --output /backups`
2. Follow `backup_last_ok` and `backup_age_seconds` in the monitoring. Alert on `backup_last_ok`: `backup_age_seconds` also restarts after a failed backup.
3. To restore: stop the clients that write, run `curl -b cookies --data-binary @<archive> http://<host>:8089/api/restore`, log in again with the accounts of the archive, then restart the clients. On a stopped instance, or for the fastest restore of a large archive, use `elysiandb restore <archive> --force`.
4. Space for a restore: the compressed size of the archive in the data folder for `POST /api/restore`, plus the restored data. The replaced data is given back by compaction after the restore.

The date is UTC, in ISO 8601 basic format (`20261101T091400Z`), so names are valid on every filesystem and sort by date.

### Archive layout

```
manifest.json            format, format version, ElysianDB version, created_at, engine,
                         documents per entity, schemas, KV key count, SHA-256 of every file,
                         and `skipped` and `skipped_kv_keys` in incomplete archives only
security/users.key       the key that verifies password hashes
schemas/<entity>.json    every schema, manual or inferred
entities/<entity>.jsonl  one document per line, in list order
kv/keys.jsonl            {"key", "value", "encoding", "expires_at"} for every KV key
```

Entity names are escaped in paths: characters other than letters, digits, `_`, `-` and `.` become `%XX`. A KV value that is not valid UTF-8 is stored in base64, with `"encoding": "base64"`. A KV key that is not valid UTF-8 cannot be saved: the backup fails and gives their number, see [KV keys that block a backup](#kv-keys-that-block-a-backup). An archive that holds an empty KV key or an entity with an empty name needs a version of ElysianDB later than 0.4.0 to be restored: an older version refuses it before it changes anything. Other archives are not affected by this. Update `elysiandb backup --url` together with the server, or it refuses such an archive. `expires_at` is a Unix timestamp, absent for keys without TTL. Keys under `api:entity:`, which hold the REST API indexes, are rebuilt from the documents instead of being saved. Sessions are not saved.

Two backups of the same data hold the same files; only `created_at` in the manifest differs.

### Restore rules

* The manifest and the SHA-256 of every file are checked, and every file is read, before anything is touched. An archive with a newer format version, a bad checksum, a missing or unexpected file, or an invalid line is refused with `400`, and the data is left as it was.
* A restore replaces everything, without merging: documents, entity types, schemas and KV keys that are not in the archive no longer exist afterwards.
* The order is: `users.key`, then schemas, then documents, then KV keys. Keys that have already expired are skipped; the others keep their expiration date.
* Documents are written as they are stored in the archive, without schema validation: the checksums guarantee that they are the documents of the backup.
* Every session ends, the session that ran the restore included. Log in again with the accounts and passwords of the backup: the previous `admin` is replaced by the one in the archive.
* After `POST /api/restore`, check that you can log in as `admin` before you restart ElysianDB. If you cannot, see [Missing or damaged admin account](#missing-or-damaged-admin-account).
* In `basic` and `user` modes, an archive without an `admin` account is refused before anything is changed, unless `ELYSIANDB_ADMIN_PASSWORD` holds a password of at least 8 characters: the `admin` account is then created with it. `POST /api/restore` reads the variable of the running server, so restart the server after setting it. In the other modes, the restore creates no account.
* The answer reports what was restored:

```json
{ "status": "restore completed", "entities": { "book": 2, "empty": 0 }, "schemas": 3, "kv_keys": 12, "kv_keys_expired": 0 }
```

A restore erases the current data and keeps no copy of it. Before a restore, make a backup, and keep both archives as files until the restore succeeds. If a restore fails, remove the cause, for example a full disk, then restore the same archive again: it was fully checked before anything was erased. To go back to the previous data, restore the backup you made before.

If the data cannot be written once the restore has started (a full disk), the answer is `500` and the instance is left partly restored: run the restore again. If the mark of the restore cannot be removed at the end, the answer is `500`: remove the cause and run the restore again. If `users.key` cannot be written, no document is changed and the answer is `500`: remove the cause and run the restore again. If your login is then refused, stop the server and run `elysiandb restore <file>`. A restore stopped by a crash leaves a mark in the data folder, and a panic during a restore stops the process with the same mark. Until `elysiandb restore` completes, every command that opens the storage, the server included, refuses to run: it logs the `ERROR` `` a restore was interrupted, run `elysiandb restore` again before starting `` and exits with code 1. `elysiandb help` and `elysiandb backup --url` still run. If that mark cannot be read, for example after a disk error or with a denied permission, the same commands refuse to run with `cannot read RESTORING: <cause>`, and a running server answers `GET /api/backup` with `500` `{"error":"unable to create the backup"}`, writes no periodic backup and removes no old archive. Nothing is changed: check the disk and the permissions of the data folder. A refused command can then be run again, and a running server makes backups again without a restart. A `POST /api/restore` that failed can be run again while the server runs; after a restart, only `elysiandb restore <file>` repairs the data, so keep the archive as a file. Until a restore succeeds, `GET /api/backup` is answered `503` with `{"error":"the last restore did not finish, no backup is made until a restore succeeds"}`, and no periodic backup is written and no old archive is removed: each period logs the `ERROR` `periodic backup failed`.

Only one restore runs at a time. A `POST /api/restore` sent while another one is running is answered `409` with `a restore is already running` and changes nothing. While a restore replaces the data, `GET /api/backup` is answered `503` with `{"error":"a restore is running"}` and `Retry-After: 30`, and no periodic backup is made. A backup started before the restore goes on and holds the data from before it. A restore discards the open transactions: committing one afterwards answers `400` with `{"error":"transaction not found"}`.

Requests are served while the archive is checked. A restore then waits up to 30 seconds for the writes in progress, and refuses new ones meanwhile. Reads are refused too during this wait. If they do not finish in time, the data is not changed, the answer is `503` with `{"error":"writes are still running, the data was not changed, run the restore again"}` and `Retry-After: 30`, and requests are served again, unless an earlier restore did not finish: run the restore again.

While a restore replaces the data, every request under `/api/` and `/kv/`, and `POST /reset`, is answered `503` with `{"error":"a restore is running"}` and `Retry-After: 30`, and no periodic backup is made. A read that began before the restore can get this answer too. `POST /api/restore` keeps its `409`. Login, logout and `GET /api/security/me` are not refused either. `/health` and `/ready` answer as usual. In `basic` and `user` modes the accounts are erased and replaced meanwhile, so the routes that need a login, `POST /api/restore` included, can answer `401`.

After a restore that did not finish, the same requests are still refused, with `{"error":"the last restore did not finish, the data is not available"}` and no `Retry-After`, until a restore succeeds. `POST /api/restore`, login, logout and `GET /api/security/me` stay open. Without authentication and in `token` mode, run the restore again through the API. In `basic` and `user` modes, the accounts may have been erased: stop the server, run `elysiandb restore <file>`, then start it again. If the accounts of the archive are back, an administrator can log in and run the restore over HTTP. While the disk is full or failing, a write can be answered `507` `{"error":"disk full"}` or `503` `{"error":"storage write failed"}` instead, with `Retry-After: 30`. `GET /api/backup` keeps its own message, given above.

Stop the clients that write to ElysianDB before a restore: the writes made while the archive is checked are lost when the data is replaced.

### Documents that cannot be read

When a list, a query, a count or a read by id needs a stored document that cannot be read, it answers `500`, and an `ERROR` names its entity and its id, at most once a minute. A list, or a filter or a sort that uses an index, can return a document as it is stored, without checking its content: if the disk damaged that content, the response can be a `200` with invalid JSON. A count that does not need to read the document still counts it; a count that has to read it answers `500`.

An ACL that cannot be read refuses the request with `500`. Write the rights again with `PUT /api/acl/<user_name>/<entity>`: it replaces the whole set, and a right left out of the body is denied. `PUT /api/acl/<user_name>/<entity>/default` restores the rights of the role, which may be more than the ACL granted.

A document stored as `null` is treated as absent, with two exceptions. A list or a query can still return it as `null`, or leave it out of its page, which is then shorter than `limit`. A count that does not read the documents, such as the number of documents of an entity, still includes it. Replace it with a complete `POST /api/<entity>` with the same id.

A backup fails when a stored document cannot be read or is no longer a JSON object, and writes no archive. It names every such document in the log with its entity and its id, never its content, after reading everything. `GET /api/backup` closes the connection before any data of the archive is sent: `curl` reports an error and can leave a partial file, delete it. It can also answer `500` `{"error":"unable to create the backup"}` before anything is sent.

An inferred schema nested too deep to be read does not fail the backup: it is left out with a `WARN`, and a later write builds it again. A manual schema in that state fails the backup.

A document is also unreadable when its part of the log is cut or missing, or when the disk refuses to read it. Any other error, such as a denied permission, stops the backup. When the disk returns a read error, the backup stops at that document without reading further, unless `--skip-unreadable` is used.

A document stored as `null` is not one of them: it counts as absent, the backup leaves it out, names it in a `WARN` and stays complete. To end the warning, send the complete document again with `POST /api/<entity>` and the same id. An access rule stored as `null` is the exception: it counts as a document that cannot be read, so that a restore never gives more rights than before.

A backup also saves the documents of an entity that is missing from the list of entity types, and names it in a `WARN`; a restore adds the entity to the list.

A backup also fails when an entity name is not valid UTF-8, and `--skip-unreadable` leaves that entity out. An entity with such a name, no documents and a schema does not make it fail: the backup leaves it out, names it in a `WARN` and stays complete. When the server could not read the exact name of an entity at the start, its documents are saved under a name that ends with `-unreadable-<n>`, without its schema. Send a manual schema again with `PUT /api/<entity>/schema`. A backup also fails when `users.key` is missing or empty while accounts exist: no new key is created.

The backup is refused before anything is written: `GET /api/backup` answers `500` `{"error":"unable to create the backup"}`, the command and the scheduled backup write no archive, and no earlier backup is removed. The log shows such a name with its bytes escaped, for example `"a\xffb"`, and in the `octal` attribute as `printf` takes it.

To get out of this, stop the server and copy the data folder, start it again, then stop the writes to the entity, copy its documents to an entity with a new name, then delete the old entity. Use an account that may read the entity: an admin who lost this right would see no document and still delete them all. The name must be sent as raw bytes, not percent-encoded. `elysiandb backup` prints the commands that use the old name, for the first ten names. A nested document with `@entity` and other fields is merged into the linked document, as in any `POST`: if the linked document must not change, first replace the nested document in `page.json` with a link that holds only `@entity` and `id`. On a running server, with `\377` standing for the byte `ff`:

```bash
curl -b cookies -o page.json --request-target "/api/$(printf 'a\377b')?limit=1000&offset=0" "http://localhost:8089"
curl -b cookies -X POST -H "Content-Type: application/json" --data-binary @page.json "http://localhost:8089/api/new-name"
curl -b cookies --request-target "/api/$(printf 'a\377b')/count" "http://localhost:8089"
curl -b cookies -X DELETE --request-target "/api/$(printf 'a\377b')" "http://localhost:8089"
```

Read the pages until the answer is `[]`, adding 1000 to `offset` each time, and send each page, except the empty one, to the new name. If the answer is `request body too large`, lower `limit` and add the same number to `offset`. A document that cannot be read, or stored as `null`, stops the copy of its page: repair or delete it first. Delete only once both counts are equal to the number of documents given by the `WARN` at the start of the server. The copies belong to the user who sends them. The manual schema, the access rules and the hooks of the old entity are not copied. A name that holds `/`, `?`, `#` or a control character cannot be sent this way: only `--skip-unreadable` writes an archive, without this entity.

Delete the document with `DELETE /api/<entity>/<id>`, or replace it with a complete `POST /api/<entity>` with the same id. The document then belongs to the user who sent the request. Delete all the documents that cannot be read of an entity one after the other, preferably in a single transaction: each deletion can make the indexes of the entity rebuild. For the internal entities: delete the user and create it again (for `admin`, see [Missing or damaged admin account](#missing-or-damaged-admin-account)): its permissions go back to the defaults of its role, so set them before you give out its password; write the rights again with `PUT /api/acl/<user_name>/<entity>`; delete the hook; or send the schema again with `PUT /api/<entity>/schema`, which makes it manual. If a data page is damaged and the write is answered `500`, restore a backup.

A single unreadable document prevents any new index on its entity. A request that needs to read it answers `500` until you delete or replace it. Other requests still work.

`elysiandb backup --skip-unreadable`, on a stopped instance only, leaves these documents out. The archive is named `elysiandb-backup-<date>-incomplete.tar.gz`, has format version 2 and lists the number of documents missing per entity in `skipped`. KV keys whose value cannot be read are left out too: `skipped_kv_keys` counts them, the archive does not hold their names, and the log of the command gives their number and the log segments, not their names. The exit code is `3`. Older versions and `POST /api/restore` refuse it. `elysiandb restore` says what is missing, shows the first ids and asks to type `incomplete`; `--force` is refused. Restore an incomplete archive into a new data folder, and keep the old folder and the archive: what is left of the missing documents is only in the old folder. Incomplete archives are never removed automatically, and `store.backup.keep` does not count them.

A skipped account has no access. If you create it again, it gets the default permissions of its role (an admin gets every permission), even if its previous permissions were restored, and it owns the documents stored under its name. Set its permissions before you give out its password. After `elysiandb create-user`, start the server first: the default permissions are created at that start.

`--skip-unreadable` reads each document once, tries again twice after a disk error, and no longer does so after 20 errors. `skipped` lists up to 1,000 ids per entity, within 64 KB per entity and 8 MB in all; `ids_truncated` says that a list is cut, while `documents` stays exact. Ids that are not valid UTF-8 are in `ids_percent_encoded`. The output folder needs room for the uncompressed documents plus the archive. An interrupted command can leave a `.elysiandb-backup-parts-*` folder there, which holds your data: delete it.

If the disk returns errors, first copy the data folder to a healthy disk with a recovery tool and run the command on the copy, because opening a data folder writes to it. Write the archive to another disk. When many documents are lost, restore the incomplete archive into a new data folder instead of deleting them one by one. When a nested document is lost, repair it before its parent.

A document whose own id is missing or different is saved under the id it is stored with, and a `WARN` names it.

### KV keys that block a backup

A backup fails when a KV key is not valid UTF-8 or when its value cannot be read, and gives the number of such keys.

1. List their names, on a stopped instance only: `elysiandb backup --show-keys`. It writes no archive: it prints the names of the KV keys that cannot be saved or read, encoded for an address, and exits with an error. These names can contain secrets: protect this output.
2. A name followed by a cause in parentheses is a key whose value cannot be read. Do not delete it first: if log files were moved, stop the server and put the originals back. Otherwise write the key again with `PUT /kv/<name>`, with the name itself and not its encoded form, or leave it out with `elysiandb backup --skip-unreadable`: `skipped_kv_keys` counts these keys in the manifest, without their names. Delete the other keys. Start the server and send, with an administrator account, `DELETE /kv/` followed by the printed name. For a key printed as `%FFabc`, that is `DELETE /kv/%FFabc`. `GET` on the same path shows the value as text; to keep an exact copy, stop the server and copy the data folder. A name too long for the request line needs a larger `server.http.maxHeaderKB`.
3. A name that holds `*` or `?` gets no address, because such a name is deleted by pattern. Never send `%2A` alone: `DELETE /kv/%2A` deletes every key. To delete such a key:
    1. Stop ElysianDB, copy the data folder and start it again.
    2. Write the name in its protected form: `%5C` before each `*` and each `\`, and `%XX` for every byte that is not a letter or a digit. The key made of `a*` and the byte `F6` is `a%5C%2A%F6`, and the key made of `a?` and the byte `F6` is `a%3F%F6`.
    3. Send `GET /kv/<protected form>`: it shows the keys that will be deleted. The search by pattern ignores case and reads every byte that is not UTF-8 as the same character: the keys that differ from the name only in that way are deleted too, so expect them in this answer. Keep this answer: you need the other keys and their values in the next step.
    4. If `GET` answers an error, or shows a key you did not expect, do not send `DELETE`. Without `%5C`, `DELETE /kv/a%2A%F6` can delete every key that starts with `a` and ends with such a byte, and `DELETE /kv/a%2A` deletes every key that starts with `a`. If the answer shows only the keys you expect, send `DELETE /kv/<protected form>`, for instance `DELETE /kv/a%5C%2A%F6` or `DELETE /kv/a%3F%F6`, then write these other keys again with `PUT /kv/<name>`. `PUT` takes the name as it is and does not decode `%XX`, so use a client that sends the name unencoded, such as `curl --globoff`. A name that holds `/`, `?`, `#`, a space or a control character, or a value that is not valid UTF-8, cannot be written again this way: keep the copy of the data folder. `GET` does not show an expiry: add `?ttl=<seconds>` for a key that must expire.

    A key with an empty name gets no address either. If its value cannot be read, `elysiandb backup --skip-unreadable` leaves it out of the archive.

### Security

The archive holds `users.key` and the password hashes: it gives the same access as the data folder. Store it like the data folder, and do not send it to someone who should not administer the instance. Archives written by `elysiandb backup` are only readable by their owner (`0600`).

### Versions

The manifest records the engine and the ElysianDB version. The format version lets a newer ElysianDB read older archives; an ElysianDB refuses archives whose format is newer than its own.

### Limits

`GET /api/backup` and `POST /api/restore` have no size limit and do not follow the 4 MB (`server.http.maxRequestBodyMB`) and 3-second limits of the other routes. `POST /api/restore` stops when the client sends nothing for 5 minutes. It writes the archive received to a temporary file in the data folder, checks it, and only then replaces the data, so a bad archive leaves the data as it was; such files left by a crash are removed at the next start.

Other routes keep their limits. On a stopped instance, `elysiandb backup` reads the data folder directly, and needs no temporary folder unless `--skip-unreadable` is used.

`GET /api/backup` and `POST /api/restore` take precedence over the generic routes: an entity named `backup` cannot be listed, and documents cannot be created in an entity named `restore`, as with `export`, `import` and `query`.

## Upgrading

### Upgrading from 0.4.0

Before the upgrade, stop the server and run `elysiandb repair-log --check` with the new version on its data folder: it changes nothing and says what to do.

If the `log` folder holds `.damaged` files from an earlier start, keep them there until two checkpoints of the new version have succeeded after new writes. The first start on a folder written by an earlier version rebuilds its indexes in the background. Until it ends, filtered and sorted lists are slower. If an index of the earlier version cannot be read, the log can show `a background task failed, it will run again` once, with the task `page cleaning`. The index is built again from the documents.

Take a backup with 0.4.0, before you install the new version, and keep it. Then check these points before you start the new version:

* **TCP.** The TCP port is not opened. Move TCP clients to the KV HTTP API first (see TCP Protocol).
* **Log limits.** `store.crashRecovery.maxReplayMB` must be at least 256 and at least twice `store.crashRecovery.maxLogMB`. With a `maxLogMB` above 256, set it first (see Crash recovery limits).
* **Durability.** With crash recovery on, which is the default when the key is absent, `store.durability: default` syncs the log before each answer, so each write waits for a disk flush. `store.durability: write` answers once the log is written, before it is synced (see Durability).
* **Authentication.** `security.authentication.enabled` needs a value when it is present. With `basic` or `user` authentication, ElysianDB does not start without `users.key` or without the `admin` account (see Missing or damaged admin account).
* **Host names.** Without authentication, a real domain name can need `server.http.allowedHosts` (see Allowed hosts).
* **Permissions.** In `user` mode, check the accounts that send nested documents (see Nested Entity Creation).
* **Transactions.** Use each transaction with the account that opened it, and do not rely on the format of its id.
* **References.** A document holds a limited number of references (see Documents beyond the reference limits).
* **Unreadable documents.** 0.4.0 could hide a document that cannot be read. Now, reads and updates that need it answer `500`, and backups fail until you delete it or replace it with a complete `POST` with the same `id`. Check that your first backup succeeds after the upgrade (see Documents that cannot be read).

#### Documents beyond the reference limits

A document holds at most 8,192 distinct references, each with a path of at most 128 bytes, its field names joined by dots. A stored document beyond a limit can be read and deleted. An update that leaves it beyond the limit is answered `400`. `GET /api/backup` creates a backup that contains it without a warning, and its restore is refused before any data is changed. `elysiandb backup` and the periodic backups fail and write no archive. To find and correct such documents:

1. Export the data of the 0.4.0 instance with `GET /api/export`, and import it with `POST /api/import` into an empty instance of this version that you can throw away. Set `api.import.maxBodyMB` on it if the export is larger than 4 MB. If some documents are beyond a limit, the answer lists them with their entity and id, and nothing is imported.
2. Shorten or delete the listed documents on the 0.4.0 instance. An update merges fields: to remove one, send it as `null`.
3. Import a new export until nothing is listed: a document beyond both limits is listed for one limit at a time. Start each time from an empty instance.
4. Take a new backup, and restore it into an empty instance. The restore also checks what an export does not contain, such as the schemas.

#### Going back to 0.4.0

To go back to 0.4.0, restore the backup you made with 0.4.0 before the upgrade into an empty data folder, and start 0.4.0 on it. Writes made since that backup are not in it.

### Behavior changes since 0.4.0

* Without authentication, ElysianDB checks the host name of HTTP requests when `server.http.allowedHosts` is set, as in the files of the repository and of the Docker image, or when it is not set and `server.http.host` is a loopback address. A name with a dot that is neither local nor listed is answered `403` (see Allowed hosts).
* `GET /config` shows `AllowedHosts` under `Server.HTTP`.

### Upgrading from 0.2.4

This version replaces the storage engine (see Storage engine internals). Take a backup with `elysiandb backup` before the upgrade, as for every upgrade.

At the first start on a 0.2.4 data folder (`elysiandb.json`, `elysiandbjson.json`, `elysiandb.expiration.json` and the recovery logs), ElysianDB migrates it:

1. it checks that the disk has at least twice the size of the 0.2.4 files free;
2. it reads them as 0.2.4 does: it replays the recovery logs when `store.crashRecovery.enabled` is set to true in the file, drops the keys that expired, and repairs the list of entity types and the id indexes;
3. it writes everything into the new engine in the `.migration` sub-folder, documents in the order of the 0.2.4 lists;
4. it reads the result back and compares every document, KV key and expiration date; any difference stops the start and leaves the folder untouched;
5. it switches to the new files, moves the 0.2.4 files to `legacy-0.2.4/` (they are never deleted), and logs `storage migrated` with the counts.

`users.key` and `sessions.json` keep their place and format. Complete archives keep format v1: archives of 0.2.4 restore on this version, and archives of this version restore on 0.2.4, except one that holds an empty KV key or an entity with an empty name, which needs a version later than 0.4.0.

The first start announces the migration and its estimated duration in the logs, and refuses to start if the disk does not have the space the first step asks for. An interruption at any step leaves the 0.2.4 files in place, and the next start finishes the job.

Data folders written by earlier builds of this version are read as they are: `MANIFEST` format 1 is upgraded at the first start (see Storage engine internals), and format 2 folders gain the bitmap and composite indexes, `MANIFEST.prev` and the `previous_lsn`, `derived_indexes` and `index_origins` fields of `MANIFEST`.

To upgrade from an earlier version that already uses this storage engine, take a backup, stop the server and start the new binary on the same folder. To go back to 0.4.0, see [Going back to 0.4.0](#going-back-to-040).

To go back to 0.2.4:

* without the writes made since the upgrade: stop ElysianDB, move the files of `legacy-0.2.4/` back to the data folder, remove `MANIFEST`, `log/`, `pages/`, the `kv-*` file and `legacy-checkpoint/`, and start 0.2.4;
* with them: run `elysiandb backup` and restore the archive with 0.2.4, or run `elysiandb export-legacy --output <empty folder>`, which writes a 0.2.4 data folder (with `users.key` and `sessions.json`), and start 0.2.4 with `store.folder` set to it.

#### Behavior changes since 0.2.4

All of them fix defects of 0.2.4:

* Documents written at the same time on one entity are no longer missing from lists, counts and sorted lists, and a write made while a sort index is built is no longer missing from it.
* Sorts give ties in insertion order and put documents without the sorted field last, in both directions. Values of different types are ordered like the Query API sorts them: numbers, dates, strings, booleans, then other values.
* The `api:entity:*` keys are no longer KV keys. `GET` and `MGET` on `api:entity:types:list` and on the id index of an entity (`api:entity:<entity>:internal:index:id`) still answer in the same format, built from the engine; wildcard listings no longer return them, and `SET` and `DEL` on them are ignored instead of breaking the REST API.
* `/stats`: `total_requests` counts every HTTP request and TCP command, and `keys_count` counts the KV keys only.
* API cache entries expire at their TTL, the cache holds at most `api.cache.maxMB`, and a cached response that includes documents is invalidated when one of the entities involved changes.
* A transaction is written as one batch: after a crash, either all of its changes are there or none.
* Writes made during a flush or a shutdown are no longer lost, and a crash during a write to disk no longer prevents the next start.
* `countOnly` no longer runs `post_read` hooks, which cannot change a count.
* Sessions are kept in memory and `sessions.json` is written when they change. Expired sessions are removed at the next session change instead of during a request, and a change made to `sessions.json` by hand needs a restart.
* `GET /api/backup` and `POST /api/restore` no longer have the limits of the other routes, and `GET /api/backup` no longer answers with a `Content-Length`.
* `GET /health` answers `503` while the hook views are computed for the first time; during the log replay that comes before, the server does not listen yet (see Health and readiness).
* The `elysiandb` commands open the data folder without background work and close it cleanly, so the next start no longer reports an unclean shutdown. They cannot run on the folder of a running server.
* The REST API filters through references (for example `filter[author.name]`) and the sort indexes use the referenced documents' current values.
* Under overload, heavy requests beyond `api.query.maxQueued`, or waiting longer than `api.query.queueTimeoutMs`, are answered `503` `{"error":"server busy"}` with `Retry-After: 1` instead of waiting; set both to `-1` to wait as 0.2.4 did. The work of a request whose client left is stopped (`api.query.cancelOnDisconnect`). With an explicit `store.memory.limitMB`, a request that the memory budget cannot hold gets the same answer.
* A write is answered only once the log has accepted it: on a full disk, it is answered `507` instead of being acknowledged with a change that a crash would lose (see Degraded cases).

### Upgrading from 0.2.1

From this version on, take a backup with `elysiandb backup` before each upgrade, and keep the archive until the new version runs. ElysianDB 0.2.1 has no backup command: to upgrade from it, stop ElysianDB, copy the data folder, `users.key` included, then start the new version on the same folder.

### Behavior changes since 0.2.1

* `GET /api/export` no longer contains accounts (`_elysiandb_core_user`) and ACLs (`_elysiandb_core_acl`). If you saved your accounts with an export, switch to `elysiandb backup` or `GET /api/backup`: an export does not keep them.
* `POST /api/import` ignores accounts and ACLs found in a dump, and lists them in `ignored`.
* `POST /api/import` checks every document first: if one does not match a manual schema, the answer is `400` and nothing is written. It used to answer `200` and drop the document.
* `POST /api/import` replaces the documents of each entity in the dump: documents that are not in the dump are deleted. They used to stay readable by id while missing from lists.
* `GET /api/backup` and `POST /api/restore` are new: an entity named `backup` can no longer be listed with `GET /api/backup`, and documents can no longer be created in an entity named `restore` with `POST /api/restore`.
* `elysiandb help` lists the commands in alphabetical order, with the new `backup` and `restore` commands.
* The default `admin` password is only accepted from the machine that runs ElysianDB. Change it, or set `ELYSIANDB_ADMIN_PASSWORD` before the first start, to log in from another machine (see Default admin password).
* Repeated failed logins get `429` with a `Retry-After` header for a growing delay (see Failed logins). Behind a reverse proxy, list it in the new `server.http.trustedProxies` setting.
* `security.authentication.mode` must be `basic`, `token` or `user` when authentication is enabled: ElysianDB no longer starts with another value or without one.
* Sessions opened with a previous version end after the upgrade: log in again. Sessions now end when their account is deleted, changes role or changes password.
* New passwords must have at least 8 characters, `POST /api/security/user` answers `409` for an existing username, and `PUT /api/security/user/<user_name>/password` answers `400` without a `password` field.
* Browser requests that change data from a page of another origin get `403` unless the origin is in `server.http.cors.allowedOrigins`.
* Responses carry security headers, and the hooks script editor of the Admin UI is served by ElysianDB instead of a CDN (see HTTP response headers).
* Hook scripts are stopped after 2 seconds, work on a copy of the document, and `ctx.query` returns an empty list for core entities.
* `POST /api/import` skips core entities other than hooks, and refuses documents that reference a core entity.
* An unauthenticated TCP connection is closed after 30 seconds without a command.
* Files of the store folder are readable by their owner only (`0600`), existing ones included: ElysianDB changes their mode at startup.
* Log lines have a new format (see Logging), are written immediately, and `log.flushIntervalSeconds` is ignored with a warning. Lines that used to be lost (the last seconds before a shutdown or a fatal error, and everything logged by the `elysiandb` commands) are now written.
* ElysianDB exits with code `1` when the configuration file is missing, unreadable or invalid. It used to exit with code `0` in some of these cases.
* The startup and shutdown messages (`Storage`, `Ready`, `HTTP`, `TCP`, `Admin dashboard`, `Persisted`, `Goodbye`) are now log lines, and the banner is only printed when the output is a terminal.
* A failed flush to disk now keeps the recovery log instead of clearing it, and is reported as an error.
* Every HTTP answer carries an `X-Request-Id` header.
* `RESET` and `POST /reset` delete the KV keys but keep the REST API indexes and the list of entity types. They used to delete them too, which emptied every list and stopped ACLs from being created for new entity types (the second document of a new type got `403`).
* At startup, ElysianDB rebuilds the list of entity types and the id indexes from the documents when they do not match, which repairs stores broken by a `RESET` of a previous version.
* `GET /monitoring/...` endpoints are new, and `GET /metrics` when Prometheus is enabled.

---

## Storage Engine

ElysianDB runs on its own storage engine, Ariane, designed together with the API: it knows entities, insertion order, references, schemas, the filter language and hooks. It is the only engine, and it requires no external dependencies.

It is used by default, and `elysian.yaml` names it `internal`:

```yaml
engine:
  name: internal
```

Any other `engine.name` stops ElysianDB at startup.

It offers:

* An append-only log that holds the data, with group commit and checkpoints, behind a tested durability layer
* Copy-on-write entity state, so that reads never wait for writes
* Automatic indexes for sorts, filters, search and references, in the form that suits each field
* A memory budget that limits the caches and the working memory of requests
* Full compatibility with all ElysianDB features (REST API, Query API, ACLs, hooks, transactions, Admin UI)

See Storage engine internals below.

ElysianDB is in active development and **not yet recommended for production**. It is well suited for prototyping, embedded deployments, internal tools, and high-performance read-heavy workloads.

---

### Storage engine internals

This section describes Ariane, the ElysianDB storage engine (`engine.name: internal`).

**The log is the data.** Every document and KV change is appended once to log segments (`log/000001.seg`, …, sealed at 64 MB), as the exact JSON the API returns. The changes of one request or of one transaction form a batch with a CRC32-C checksum, which a replay applies entirely or not at all. One writer writes the batches of every waiting request together (group commit).

**Entity state.** For each entity, the engine keeps the position of each document in the log, its insertion order, the id directory and the indexes as persistent trees of pages (`pages/000001.pgs`, …). Pages hold their keys and values as plain bytes, and the pages used least are dropped from memory and read back from disk when the memory budget is reached. A write builds new versions of the few pages it touches, changes the pages it already copied in place within the same batch, and publishes them at once: a reader works on a consistent snapshot without any lock, and a write locks only its entity for a few microseconds. Deleting a document costs the same at 1,000 or 1,000,000 documents, and `DELETE /api/<entity>` is immediate. Writes that read a document first (updates, sub-entity merges) are checked at commit and replayed if another write changed that document meanwhile, so no update is lost.

**Indexes.** Indexes only narrow the documents a request looks at: results, their order and counts are exactly the ones a scan of every document would give. A field gets a sort index the first time it is sorted on and a filter index the first time it is filtered on; they are built in the background, while requests keep working without them, then kept up to date by every write. The indexes an entity is waiting for are built together in one pass over its documents, oldest request first, within the share of the memory budget for index builds; an entity of up to 512 documents gets its indexes at once. ElysianDB uses several forms:

| Form | Used for |
| ---- | -------- |
| ordered (`f:<field>`) | Equality, ranges, prefixes, `contains`, arrays (each element is an entry) and dates; exact counts by rank |
| bitmap (`b:<field>`) | The same filters on fields with few distinct values (a status, a kind, a boolean): one bitmap per value and per range of 4,096 documents, combined and counted without reading documents |
| composite (`c:<field>,<sort>`) | An equality filter on one field with a sort on another: pages at any `offset` and counts are read by rank, without walking the documents before the page |
| sort (`s:<field>`) | Sorts and pagination by rank, ties in insertion order, missing values last |
| full text (`search`) | `search`, with an index of three-character sequences |
| references (`r:`) | Filters through references (`filter[author.name]`), with the index of the referenced entity |

**Planner.** For each filter, the planner counts how many documents the index of each condition would keep (by rank on ordered indexes, from the bitmaps otherwise), starts from the most selective one and checks the others on its candidates only, instead of collecting every condition. A filter with an equality and a sort uses a composite index when one exists and the field holds only strings; a page of `pre_read` hooks reads documents one by one until it is full.

**Index advisor.** Every minute, ElysianDB looks at the indexes of entities of more than 4,096 documents: a filter index on a field with at most 64 distinct values is turned into a bitmap, and back into an ordered index if the field later holds more than 1,024 values. A pair of equality filter and sort seen eight times on such an entity gets a composite index. These changes wait for the end of a mass insert into the entity. An index unused for an hour is released (its memory and its upkeep on writes) and rebuilt at its next use; emptying an entity (`DELETE /api/<entity>`) brings all its known indexes back, so that they follow the next mass insert instead of being built afterwards; under memory pressure that lasts, the least used indexes idle for ten minutes are released first. The indexes the `ctx.query` calls of a hook need are found when the hook is created, changed or loaded (and otherwise at its first run), built in advance and kept while the hook exists (`pinned`). Indexes have no configuration and are not managed by hand; their list, form, origin, state, size and uses are in the monitoring (see Monitoring).

**Checkpoints and restarts.** Every `store.flushIntervalSeconds`, when `store.crashRecovery.maxLogMB` of log has been written, or as soon as the pages changed since the previous checkpoint reach their share of the memory budget (256 MB without a budget), the engine writes those pages (never the documents again, never the unchanged pages) and switches `MANIFEST` to the new roots, without holding any lock that requests or the monitoring wait for. Pages are written and synced 4 MB at a time, with a pause as long as the sync after each slice, at the lowest disk and CPU priority on Linux, and page reads never wait for them, so that a checkpoint stays out of the way of writes, on a mechanical disk in particular; the pauses are skipped when the changed pages pile up. Its duration depends on the writes since the previous checkpoint, not on the size of the database. When the changed pages reach twice their share, writers wait for the checkpoint, so that memory stays bounded during a mass insert. A checkpoint that `store.crashRecovery.maxLogMB` calls for is spaced from the previous one by ten times its duration, until twice this amount of log (at least 256 MB) has been written. The previous checkpoint is kept as `MANIFEST.prev`, with its pages and the log written since: if the last checkpoint is missing or damaged at startup, ElysianDB starts from the previous one and replays the log from there. A disk error while it is read stops the start instead (see A checkpoint that cannot be read). A restart opens the roots named in `MANIFEST`, reads pages on demand and replays the log written after the checkpoint, so its time depends on the recent writes, not on the size of the database. A torn last batch, left by a crash, is dropped. A folder written by an earlier build of this version (`MANIFEST` format 1) is upgraded at its first start; the previous checkpoint file is kept in `legacy-checkpoint/`.

**Compaction.** In the background, a log segment with less than half of live data is rewritten into the current one, and segments that no longer hold live data are deleted after a checkpoint. Page segments are cleaned the same way, every 15 seconds at most: the live pages of the page segments least used, below half of their size, are copied by the next checkpoint, a few at a time and one only under heavy writes, and a segment is deleted once no checkpoint uses it. After an entity is emptied, or when a large part of the page segments is unused, this goes on without waiting for new writes: the disk comes back within seconds and the memory right after. The space of a deleted page segment returns to the system about 10 seconds later, once no read that started before the deletion is still running: a very long read, such as an export sent to a slow client or a backup, keeps it until it ends. The space of a deleted log segment returns about 2 minutes later; an export or a backup in progress keeps it until it ends.

**Durability.** The settings keep their meaning:

| Setting | Guarantee |
| ------- | --------- |
| `store.crashRecovery.enabled: true`, or not set | A change is written to the log and synced before the answer: it survives a `kill -9` and a power cut |
| `store.durability: write` | A change is written to the log before the answer, without waiting for the sync: it survives a `kill -9`, not a power cut. While a disk error on the log lasts, stopping the server has the effect of a power cut (see Degraded cases) |
| `store.crashRecovery.enabled: false` | Changes are written in the background every `store.flushIntervalSeconds`: a crash loses what was not written yet, up to that window while the disk answers |
| `store.durability: fsync` | The log is synced once per group of writes before the answer, even with `store.crashRecovery.enabled: false`: it survives a power cut |
| `POST /save`, TCP `SAVE` | Writes a checkpoint and syncs it, without blocking other requests |

On a disk that cannot sync folders, a power cut can leave recent files missing, and the next start can then be refused: use a disk that supports it for `store.folder`.

With `store.crashRecovery.enabled` on, a change is acknowledged only once the log has accepted it. Every file the engine writes goes through one durability layer (log segments, page segments, `MANIFEST` and the key-value checkpoint), which syncs a file before the directory entry that names it and names a new file only once it is complete. Its tests cut the power at every single write, sync and rename of a workload with checkpoints and compaction, and check that every acknowledged write is there after the restart; they also damage, truncate or remove each kind of file, fill the disk, and restart the engine many times in a row.

What each case gives:

| Event | `store.crashRecovery.enabled` | With `store.durability: write` |
| ----- | ------------------------------ | ------------------------------ |
| `kill -9`, at any moment while the disk answers (mass insert, checkpoint, compaction, backup, migration, cleaning, shutdown) | No confirmed write lost, no corruption, automatic recovery | Same |
| Power cut | No confirmed write lost, no corruption, automatic recovery | No corruption, automatic recovery; the last confirmed writes that were not synced yet are lost (the log is synced in the background every 8 MB) |
| Stop of the server (`kill -9`, `SIGTERM`, restart) during a disk error on the log | No confirmed write lost, no corruption, automatic recovery | Same as a power cut |

When the log is synced before the answer, concurrent writers share one sync, which covers all of them: its cost does not grow with the number of requests, even on a mechanical disk, but each write waits for one sync. Files are synced before the directory entry that names them, and the directory is synced after each rename.

On mechanical disks, a write that waits for the disk can take tens of milliseconds, and sometimes hundreds. Creating or deleting an entity can wait for the disk several times. Measure it on your own disks. `store.durability: write` answers without waiting for the disk, but a power failure can then lose the last confirmed writes.

**Many writes at the same time.** By default, a write is answered only after the disk has synced it. While they wait for the disk, writes of keys and documents, changes to a whole entity type and transaction commits do not keep an HTTP worker, so the other requests can use it. Imports, migrations and other administration requests keep their worker until the disk has synced them. When a very large number of writes, or very large ones, wait at the same time, the next writes keep their worker too. Raise `server.http.workers`, up to 64, if such requests make the others wait.

Every batch of the log has a checksum and its position, every page has a checksum, and `MANIFEST` is written whole under a new name with the previous one kept in `MANIFEST.prev`. So:

* a torn or truncated end of log is dropped at the next start and logged at `WARN`: those writes were never acknowledged, unless `store.durability: write` is set, or `store.crashRecovery.enabled` is off without `store.durability: fsync`;
* damage before the end of the log stops the replay there, since what follows may depend on it: the rest of the segment is kept in `<segment>.tail.damaged`, the following segments are renamed `<segment>.damaged`, an `ERROR` is logged and the server starts with what comes before. The writes that follow go to a new log segment. Keep these files in the `log` folder, even if the disk is full, until two checkpoints have succeeded after new writes: if they are removed earlier, a later start can be refused because log files are missing. If that happens, put them all back under exactly the same names, `.damaged` included. A checkpoint can be delayed while the disk is full. Restore a backup if the lost writes matter. `elysiandb repair-log --check` tells it before the start (see A damaged log);
* a log segment whose first 512 bytes are empty while data follows, and that nothing uses, does not stop the start: an `ERROR` is logged, the file is kept without being loaded, and new writes go to a new log segment. Confirmed writes may be missing, and deleted documents or removed access rights may be back: check what was written last, and restore a backup if it matters;
* a `WARN` `the last log file is empty; no recorded write is known to be missing`, with the number of the file in `segment`, means that the last log segment was found with nothing in it: the server starts and uses it again;
* when a log segment that the start needs is missing, or when the segment of the last checkpoint ends before it, the start is refused with `cannot replay the log: the log is incomplete: …` and nothing is changed; `elysiandb repair-log --check` tells it before the start, with exit code `1`. If log files were moved, put the originals back; otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss` to start without the missing writes. ElysianDB cannot know whether a newer write had already replaced part of what is missing;
* when the files of the data folder show that the log stops before the last checkpoint, the start is refused in the same way. The server can start instead, with an `ERROR`, when an earlier start had already set a damaged part of the log aside: check your recent data, or restore a backup. This check cannot find every loss: if the server prints `the last checkpoint is unreadable, the previous one is used`, check your latest writes, and restore a backup if some are missing;
* a start that finds a part of the log damaged or missing creates a new log segment before it changes the log. When it cannot, it stops with `cannot replay the log: cannot create log segment <n> at <path> (16 bytes needed)`, followed by the cause: the log is not changed. Free some disk space or check the permissions of the `log/` folder, then start again. Before that, the start may stop with `cannot write a copy of the damaged end of segment <n>`, which says how many bytes to free. A full disk does not stop a start that only has to keep a log segment whose start is empty. When the log files after it must be set aside, the start stops with an error that begins with `cannot start: the disk is full`. No data is deleted: free some disk space, then start again. Free at least 512 MiB before you start again: a few bytes are not enough to accept writes;
* An `ERROR` `an old log segment is missing, too short or damaged, keys stored in it cannot be read: …` at the start means that the values of some KV keys are in a log segment that cannot be used. The server starts, and reading these keys answers with an error. If log files were moved or replaced, stop the server, put the originals back and start again. Otherwise write these keys again, or delete them. `elysiandb backup --show-keys`, on a stopped instance, prints their names (see KV keys that block a backup).
* `elysiandb repair-log --check` says `KV keys that cannot be read: <n>` and ends with exit code `1` when the values of some KV keys cannot be read. It changes nothing.
* a record of a type this version does not know stops the start with `unknown record type <n>`: nothing in the log is changed, start the version that wrote it, or restore a backup into an empty folder. `elysiandb repair-log` refuses it too, with exit code `1`. Only the part of the log that the start replays is checked;
* a whole batch that this version cannot read stops the start with `unreadable batch`: nothing in the log is changed. Restore a backup into an empty folder, and keep the original folder as it is: it holds the only copy of the data of this batch. `elysiandb repair-log` refuses it too, with exit code `1`;
* a `WARN` `a logged batch is recovered at replay` means that a batch needed a recovery and that every record in it was read: nothing is lost. Make a backup when it appears;
* an `INFO` `a log segment is left out of compaction` means that the space of this segment comes back only when none of its data is used any more; to get it back sooner, make a backup and restore it into an empty folder;
* the same line at `WARN`, `a damaged log segment is left out of compaction`, means that a part of this segment is damaged: some documents stored in it may be unreadable or altered. Keep a copy of the data folder, and restore a backup made before the damage into an empty folder. If there is none, make a backup and, before you restore it, check that each entity has as many documents in the backup as in the database: a smaller number means that documents are missing. Count with an account that can read every document, with no write in between; accounts and ACLs are not covered by this check;
* a partly written page or an interrupted checkpoint is never read as valid: the start falls back on the previous complete checkpoint, or on the log. A disk error is not damage: it stops the start.

Limits to know: the content of the documents in the log is checked at the replay, not at each read: a read only checks that it finds the document asked for, and answers `500` otherwise. A disk that corrupts this content after the checkpoint is not noticed until the data is copied elsewhere. A corrupt page is detected when it is read: the request fails with `500` and an `ERROR` is logged, and only a restore repairs it. On a data folder written by an earlier version, with `store.memory.limitMB`, a damaged page of documents can also stop ElysianDB from counting the documents still in use in the log. It then deletes no log segment, and the log keeps growing until a complete backup is restored into an empty folder: watch the free disk space, and follow the steps given by the `ERROR` before you stop or restart the server. A backup notices a damaged document only when it is no longer a JSON object. `fsync` relies on the disk honouring its flushes: a controller with a volatile write cache without battery can lose data whatever the software does.

These guarantees are tested by cutting the process and the power at every write, sync and rename of a mixed workload with a simulated file system that loses what was not synced, and by killing the real server under load.

**Mass inserts.** A large batch does not read the pages of the indexes under the write lock of its entity. The index changes of a batch of 64 documents or more are queued, sorted by key and applied in the background, outside the lock, so that each page is read and written once for many changes. Their document ids are read before the lock is taken. A request that uses an index first brings it up to date, and can never read an index that lags. When the queue reaches the share of changed pages, writers wait for it. Page and log segments are preallocated on Linux, which keeps their blocks together on a mechanical disk and spares the file system an allocation at every write. Checkpoints are written in slices with pauses as long as the syncs, as described above, unless the changed pages reach one and a half times their share.

**Memory.** Documents and pages are kept as plain bytes. With `store.memory.limitMB` set, only the most read documents and pages stay in memory and the others are read from disk on demand, so the caches of documents and pages stay limited at any volume (see Memory budget below). Without it, everything read stays in memory. After `DELETE /api/<entity>`, the memory of its documents is released and returned to the system. Large lists are sent in parts, but their documents stay in memory until the response is sent.

**Memory budget.** With an explicit `store.memory.limitMB`, the budget is shared out, and every share is counted at its real size:

| Share | Of the budget | When it is reached |
| ----- | ------------- | ------------------ |
| Documents read most often | 10 % | The least used ones leave memory and are read back from disk |
| Pages of the engine structures | 15 % | The least used pages leave memory and are read back from disk |
| Pages changed since the last checkpoint | 8 % | A checkpoint starts; at twice the share, writers wait for it |
| Results of hook queries, views and kept sums | 12 % | The least used results are dropped; a result that cannot fit is refused with `503`; a view larger than half of the share is not kept and its loops run in JavaScript |
| Index builds | 6 %, at least 64 MB | The next build waits for the current one |
| Working memory of requests | 12 % | A request waits for memory, then is answered `503` `server busy` |

The API cache keeps its own limit, `api.cache.maxMB` (128 MB by default), and responses of more than `api.response.spoolMB` are spooled to disk. The rest is left for the working memory of the process outside the shares. While the live memory stays under about half of the budget, what the shares do not use lends up to 30 % of the budget more to the documents and pages (three quarters to the pages) and lets more changed pages gather before a checkpoint, which keeps a mass insert away from the disk; this loan is taken back as soon as the live memory grows. ElysianDB also follows the memory the process holds: above 65 % of the budget allocated, or 95 % held in total, the shares of documents, pages, index builds and requests are halved, and above 80 % or 105 % they and the results of hook queries are quartered, until the memory comes back down. A request reserves memory for the documents it decodes, the response it builds and, when it runs heavy work, an envelope of 8 MB; it gives it back when it ends.

With a small `store.memory.limitMB`, the process can hold more memory than the budget, after a peak or even at rest, sometimes until a restart. While `memory_pressure` is `2`, `/ready` answers `503` even though the server still answers most requests. Lists and queries with `includes`, `fields` or hooks can then be answered `503` `server busy`, even when they read only a few hundred kilobytes of documents. Use a budget of 256 MB or more: this makes these cases less likely, not impossible. With a smaller one, do not remove the server from a load balancer on `/ready` alone.

**One process per folder.** The engine locks `elysiandb.lock` in the data folder. A second process on the same folder, `elysiandb backup` on the folder of a running server for example, stops with an error.

**Shutdown.** On `SIGTERM`, ElysianDB stops accepting requests, lets the requests in flight finish (up to 5 seconds), writes the log, then writes a last checkpoint for up to 3 seconds. The log comes first, with all the time that is left, and the whole takes at most 8 seconds from the signal: it therefore leaves within the 10 seconds that `docker stop` gives it. With `store.crashRecovery.enabled` off and without `store.durability: fsync`, the log write is the one step that this limit does not cut, since it carries confirmed changes: on a very slow disk, the shutdown can then last longer. When the checkpoint cannot finish in time, a `WARN` says so and the next start replays the log, which is already written, without any loss. When the log itself cannot be written or synced, an `ERROR` `cannot flush the log at shutdown` says so. During a disk error on the log, the server should be kept running instead (see Degraded cases). Otherwise, when time ran out (the message carries `limit_ms`), no confirmed write is lost by the stop: every one is in the log, and with `store.durability: write` the last ones may not be synced yet, which is what a `kill -9` gives with that setting (see Durability).

**Starting.** A start reads the last checkpoint, then replays the log written since. The log is bounded: a checkpoint starts at `store.crashRecovery.maxLogMB`, and another one follows at once if the log reaches twice that value, or 256 MB when that is more. The index changes of a replay are grouped like those of a mass insert, so the duration of a start follows the size of this log, not the volume of the data. The logs announce it: `replaying the log` with the size and an estimate, `log replay in progress` every 5 seconds, `log replayed` with the duration, and `ready to serve` with the total. During the replay the HTTP server is not listening yet, so `GET /health` gets no answer; it then answers `503` for at most 5 minutes while the hook views are computed for the first time. The `HEALTHCHECK` of the image covers both with a start period of 6 minutes.

**Degraded cases.**

| Case | Behaviour |
| ---- | --------- |
| Free space under `store.minFreeDiskMB` | Writes that add data are refused with `507` `{"error":"disk full"}` and `Retry-After: 30`, TCP answers `ERR`, an `ERROR` is logged and `refused_writes_rps` counts them. Reads, queries and deletions are served, since deleting is how space comes back. Writes resume by themselves once the space is back |
| Disk error on the log, including a disk that answers that it is full | Writes and deletions are refused with `503` `{"error":"storage write failed"}`, or with `507` `{"error":"disk full"}` when the disk answers that it is full, and `Retry-After: 30`. TCP answers `ERR`, an `ERROR` is logged and the problem `recovery_write_failing` is raised. Reads and queries are served. Since deletions are refused too, space has to be freed on the volume itself. The log write is retried until it succeeds, then writes resume by themselves. Keep the server running meanwhile (see below) |
| Failed checkpoint | An `ERROR` is logged and the problem `flush_failing` is raised. Nothing is lost: the data stays in the log and the checkpoint is tried again. When the pages could not be synchronized to disk, an `ERROR` says so and the checkpoint is tried again 10 seconds later; the third such failure stops checkpoints until a restart (see Stopped checkpoints) |
| Memory at the container limit | With an explicit `store.memory.limitMB`, a budget above 90 % of the limit of the container is lowered to it with a `WARN`. The process can still hold more than the budget (see Memory budget) |

**During a disk error on the log, keep the server running.** Do not stop it, restart it, or let an orchestrator or a supervisor replace it while the problem `recovery_write_failing` is raised. This error does not change the answers of `/health` and `/ready`, since reads are served. Repair the storage instead (free space, quota, volume): the log write is retried by itself, and writes resume without a restart. With `store.durability: write`, the last confirmed writes that were not synced yet are held in memory until that retry succeeds, so stopping the server at that point has the effect of a power cut. With the default durability, or `fsync`, a stop loses no confirmed write.

A write or a deletion answered `507` or `503`, or a TCP `SET` answered `ERR`, while it was being written to the log has been applied: reads already see it, and it may or may not still be there after a restart (see Write errors). Read the data back before sending it again. With `store.crashRecovery.enabled` on, a write answered as done can be lost in two cases, both with `store.durability: write`: a power cut, and a stop of the server during a disk error on the log.

### A damaged log

`elysiandb repair-log --check`, run while ElysianDB is stopped, says `The log is damaged: <n> batches, <n> records can be replayed, up to lsn <n>, and the writes after the damage cannot.` and ends with exit code `1`. It changes nothing. Before the next start:

1. keep the server stopped, copy the whole data folder, and keep the copy;
2. if the writes made after the damage matter, restore a backup into an empty folder;
3. if you accept to lose them, start the server: it replays what comes before the damage, sets the rest aside as described in Durability, logs an `ERROR` and serves. Durability also says how long to keep the `.damaged` files.

When the header of a segment is damaged, the next start writes it again if the content of the file matches this segment, and logs an `ERROR`. `repair-log --check` reports it before the start. Otherwise the start is refused and nothing is changed, with two exceptions, both only when nothing uses the file. A file with a damaged header that holds no data does not stop the start. A file whose first 512 bytes are empty while data follows does not stop it either: the start logs an `ERROR` and keeps the file without loading it, with `.damaged` added to its name (`.damaged.2` if that name is taken) once the disk has room. The segments after it are set aside too, unless they are proved to continue the log. The rule that Durability gives for keeping `.damaged` files applies to them too. Confirmed writes may then be missing, access rights included. A following segment that only holds a write cut short is not set aside: it is cut like any torn end of the log, with a `WARN`. If the start needs one of these segments, it is refused. If the disk is too full to set these segments aside, the start stops, and this stop loses no data: free some disk space, then start again. When the header carries another segment number, the file is never loaded nor written again: the start is refused and nothing is changed, unless the file comes after a damaged part of the log, where it can be set aside with the segments that follow and an `ERROR` is logged. After this refusal, delete nothing. If the file was moved or replaced, put the original file back. Otherwise restore a backup into an empty folder, or run `elysiandb repair-log --accept-loss`. Never replace a single file of the data folder with the same file from a copy of the database: the two may have written different data since. Restore the whole backup instead.

After such a refusal, keep the server stopped and copy the whole data folder before anything else. Do not start an older version on this folder. Never publish this folder: it holds private data.

When the start is refused because log files or recorded writes are missing, stop the server and copy the whole data folder, then run `elysiandb repair-log --accept-loss` as the same system user as the server. It shows the loss and asks you to type the numbers it shows. Nothing is changed before you answer. It then makes new checkpoints without the missing writes. Another loss is refused again. If a log file cannot be recognised, the command changes nothing and names the files to move out of the `log` folder first.

After a loss is accepted, never put a single file back into the `log` folder: this does not bring the writes back, and it can replace newer ones. If you find the missing files later, keep them outside the data folder.

### A checkpoint that cannot be read

When `MANIFEST`, or the key-value checkpoint or a root page that the start needs from it, cannot be read because the system returns an error (disk, permissions, too many open files), the server does not start and changes nothing. The message starts with `cannot read` and names the file; a page file that cannot be opened is reported with the system message and its name. A missing, damaged or truncated file is not such an error: the start then uses the previous checkpoint.

Start again first: the error can be temporary, and the permissions of the data folder are worth a check. If it stays, do what the end of the message says:

* `restore a backup`: restore one into an empty folder;
* `move MANIFEST out of it`: this is only said when `MANIFEST.prev` and the files it needs can be read. Make sure the server is not restarted, copy the whole data folder, then move `MANIFEST` out of it and keep it with the copy. The copy reports an error on the file that cannot be read, which is expected. Writes can be missing if the log is damaged too: run `elysiandb repair-log --check`, which now replays from `MANIFEST.prev`, and start only if you accept its result. If the start is still refused, move `MANIFEST` back and restore a backup.

When only `MANIFEST.prev` cannot be read, the server starts, logs `MANIFEST.prev cannot be read, the next checkpoint will replace it` at `WARN`, and the next checkpoint replaces it.

### A log segment that already holds data

While the server runs, the log may refuse every write with `log segment <file> already holds data`.

First check that no other ElysianDB server uses this data folder, on this machine or on another one through a network drive. If one does, do not follow the steps below and do not move any file: copy the whole folder before you stop anything, stop both servers, then copy it again. These copies are only a last chance to recover data, not backups. Then restore a backup made before the problem into an empty folder.

Do not restart the server and do not move this file. Run `elysiandb backup --url <address>`. Once it has succeeded, stop the server, restore the archive into an empty folder and start on it. Keep the old folder.

After a restart, never move, rename or delete a file in `log/`: the server may have replayed the unexpected file and added new writes to it. Stop the server, copy the whole data folder and keep the copy, then restore a backup made before that restart into an empty folder. Writes made after the backup are only in the copy. If there is no such backup, keep the copy of the folder and delete nothing: ElysianDB cannot repair this case by itself. If a second server used the same folder, stop both and use a backup made before the second one started.

### Stopped checkpoints

A checkpoint writes the changed pages to a page segment and synchronizes them to disk (fsync). When that synchronization fails, an `ERROR` is logged and the checkpoint is tried again 10 seconds later. Checkpoints get at most 3 such failures in all: at the third, they stop until the next restart, and an `ERROR` says so.

Writes go on through the log while checkpoints are stopped, and every acknowledged write stays in the log, until the first of these bounds is reached:

* the changed pages waiting for a checkpoint reach twice the checkpoint threshold;
* more log than `store.crashRecovery.maxReplayMB` (512 MB by default) has been written since the last checkpoint (see Crash recovery limits).

From then on, document and key writes, `DELETE` requests under `/api/` and `/kv/`, and `POST /reset` are refused with `503` `{"error":"storage write failed"}` and `Retry-After: 30`, and TCP answers `ERR` to `SET`, `DEL` and `RESET`. A single `ERROR` is logged when this starts. Reads and queries are still served. The critical problem `checkpoints_stopped` and the gauge `elysiandb_checkpoints_stopped` (series `checkpoints_stopped`) show the state as soon as checkpoints stop; `/health` and `/ready` do not change.

A restart replays the log and resumes normal work; the rule of 3 attempts applies again from there.

A disk error on the log is handled as in Degraded cases, whether checkpoints are stopped or not: writes and deletions are refused while it lasts, then resume by themselves if no bound is reached. When the problem `recovery_write_failing` is raised, repair the storage and let it clear before the restart (see Degraded cases).

The conversion of the data folder at the first start and the end of a restore also try up to 3 times before they fail. The last checkpoint of a shutdown is tried once: when it fails, the next start replays the log.

### A batch of the log cannot be applied

When a batch of the log cannot be applied at the start, the server refuses to open the data folder with `a logged batch could not be applied (lsn <first> to <last>, segment <n>)`, after an `ERROR` `a batch could not be applied` that gives the same range. A start can also be stopped by the system during the replay, without this line.

`elysiandb repair-log --check` names the batch, while ElysianDB is stopped. It replays the log as a start would, with the same configuration and memory budget, then reads every data page, and writes nothing in the data folder:

```bash
elysiandb --config elysian.yaml repair-log --check
```

* `The log replays cleanly: …` and exit code `0` when every batch applies and every data page can be read; a torn end of the log, which the next start handles as described in Durability, is reported too, as is a damaged segment header that the next start writes again (exit code `1` when the file is also damaged further on). A segment with an empty start is reported instead, with the log files the next start sets aside, and the exit code is `1`;
* `The log is damaged: …` and exit code `1` when there is damage before the end of the log (see A damaged log);
* `Batch lsn <first> to <last> (segment …, offset …, … records, entities …) could not be applied: <cause>.` and exit code `3` when a batch fails;
* `The check stopped (signal …) while applying batch lsn <first> to <last> …` and exit code `3` when the system stops the replay, for example when memory runs out: the batch named is the one that was being applied;
* `The check stopped (signal …) outside the replay of a batch …` and exit code `1` when the system stops it at another moment, for example while it reads the log: no batch is named, and none should be skipped. If memory ran out, run the check again with more memory;
* exit code `2` when another ElysianDB process holds the data folder, and `1` for any other error, such as a data page that cannot be read (see below), a folder that still holds 0.2.4 files or that was never opened by ElysianDB.

The output names the range, the position and the entities of the batch, never its content.

`elysiandb repair-log --lsn <first>-<last>` then skips that batch, so that the next start replays the rest of the log. Give the exact range of a whole batch, as `--check` or the `ERROR` line give it; repeat `--lsn` when several batches fail, and they are all recorded at once, or none:

```bash
elysiandb --config elysian.yaml repair-log --lsn 401-401
```

**Skipping a batch drops all its writes.** The log cannot tell whether a batch was confirmed to a client: a batch that failed while it was being applied was never confirmed, because the server stopped before answering; a batch that only fails at a later start may have been confirmed. So the command always asks for the range to be typed again before it writes anything, and has no option to skip this question.

Before it asks, the command replays the whole log without the batches to skip, as `--check` does and without writing anything: the batches before them must apply, the batches to skip are never applied, and every batch after them must apply too. A batch named after the system stopped a `--check` is only the batch that was being applied at that moment: the command proves that the rest of the log replays without it, and refuses otherwise. It refuses with exit code `4`, and writes nothing, when:

* the range is not exactly the range of one batch;
* the batch is before the last checkpoint, so a start does not replay it, or is not in the log;
* another batch still cannot be applied without the ones to skip: the message names it, add `--lsn` with its range;
* the batch resets, creates or drops an entity, and later records write to that entity before it is reset, created or dropped again: skipping the batch would drop or change those writes, so restore a backup instead. A batch that resets the key-value store is not refused for this reason, since its later writes do not depend on it;
* the last checkpoint is missing or damaged and the replay starts from the previous one, which `--check` reports too;
* a data page is damaged and the server would stop, or can stop, at the start because of it (see below);
* the range typed again does not match (`Skip aborted.`).

Once the log replays, both commands read every data page that the next start uses, without writing anything, which can take time on a large folder. A page that cannot be read is named by its entity, its kind (`documents`, `ids` or `index`) and its place in `pages/`, never by its content. `--check` then exits with code `1`. `--lsn` refuses with code `4` when the server would stop at the start anyway, on a damaged page of documents without `store.memory.limitMB`, and when the server can stop at the start, on any damaged page of the accounts, ACLs, hooks or schemas. Otherwise it warns before it asks: the server starts, and answers `500` to the requests that read the page, and the page cleaning of each checkpoint can fail with an `ERROR` `a background task failed, it will run again`, so the space of old pages is not given back. The documents themselves are in the log, and are not read by this check. An index that the replay cannot bring up to date is rebuilt from the documents when a request needs it, and its old pages are not checked.

Skipping a batch does not repair a page. Keep a copy of the data folder first. When only pages of `ids` or `index` are damaged, outside the accounts, ACLs, hooks and schemas, no document is lost: make a backup with `elysiandb backup`, then restore it, which rebuilds these pages. The backup fails if a document cannot be read. Otherwise, restore a backup made before the damage. After the restore, every session ends, and the indexes are built again as requests use them, so the first requests can be slower.

If the root page of a tree is damaged, the data folder cannot be opened: the server does not start, and `--check` and `--lsn` exit with code `1` without changing anything. Keep a copy of the data folder, and restore a backup made before the damage into an empty folder.

When the answers match, the command keeps an exact copy of each batch in `<folder>/log/skipped-<first>-<last>.batch`, then records the batches in `<folder>/log/skipped-batches`, both readable by the owner only (`0600`) and written whole under a temporary name. A cut at any moment leaves the folder as it was or with the batches skipped, and running the command again completes it. The batches stay in the log, untouched: the next starts do not apply them and log a `WARN` `a logged batch is skipped at replay` with their range, segment and entities. After a checkpoint has passed them, a start does not replay them, and the next `repair-log --lsn` drops them from `skipped-batches`. A `skipped-batches` file that cannot be read stops the start. The copies are kept for analysis: they hold the data of the batch and never serve a start. `elysiandb reset` deletes the whole data folder, `skipped-batches` and the copies included; otherwise the copies stay, a restore included, until they are removed by hand.

An older version of ElysianDB does not read `skipped-batches`: until a checkpoint of the current version has passed the batch, it stops on it, or applies it if the cause is gone. Do not start an older version on this folder: restore a backup instead.


---

## Query API

ElysianDB provides a powerful **Query API** allowing you to express complex filters, logical conditions, sorting, pagination, projections, and counts using a single request. Queries are executed fully in-memory on top of the datastore and support nested fields and arrays.

---

### Endpoint

```http
POST /api/query
```

---

### Request Body

```json
{
  "entity": "article",
  "offset": 0,
  "limit": 10,
  "filters": { ... },
  "sorts": { "field": "asc|desc", "otherField": "asc|desc" },
  "fields": "field1,field2",
  "countOnly": false
}
```

---

### Parameters

| Field       | Type    | Description                             |        |
| ----------- | ------- | --------------------------------------- | ------ |
| `entity`    | string  | Target entity type                      |        |
| `offset`    | number  | Number of items to skip                 |        |
| `limit`     | number  | Maximum number of items returned        |        |
| `filters`   | object  | Logical filter tree                     |        |
| `sorts`     | object  | Sorting rules (`field: asc              | desc`), applied in the order of the keys |
| `fields`    | string  | Comma-separated list of returned fields |        |
| `countOnly` | boolean | Return only `{ "count": n }`            |        |

---

### Filtering Model

Filters are expressed as a **logical tree** composed of `and`, `or`, and **leaf conditions**.

#### Logical Nodes

```json
{
  "and": [ <filter>, <filter> ]
}
```

```json
{
  "or": [ <filter>, <filter> ]
}
```

#### Leaf Conditions

```json
{
  "field.path": { "operator": "value" }
}
```

A value can be a string, a number or a boolean (`{ "year": { "gte": 1980 } }`, `{ "published": { "eq": true } }`). Any other value (`null`, an array, an object) is rejected with `400`.

Nested paths and array traversal are supported automatically.

---

### Supported Operators

The Query API supports the same operators as the REST filters (see Filtering Operators below): `eq`, `neq`, `lt`, `lte`, `gt`, `gte`, `contains`, `not_contains`, `all`, `any` and `none`.

| Operator   | Description                                                            |
| ---------- | ---------------------------------------------------------------------- |
| `eq`       | Equals (supports `*` glob on strings, case-insensitive)                |
| `neq`      | Not equals                                                             |
| `lt`       | Less than (numbers, dates, or strings compared lexicographically)      |
| `lte`      | Less than or equal                                                     |
| `gt`       | Greater than                                                           |
| `gte`      | Greater than or equal                                                  |
| `contains` | Array contains the value, or string contains the substring             |

Glob patterns follow strict semantics:

* `*` matches any sequence
* `abc*def` matches prefix and suffix
* `*mid*` matches substring

---

### Nested and Array Filtering

Filters automatically traverse nested objects and arrays.

```json
{
  "categories.title": { "eq": "coco" }
}
```

Matches if **any** array element satisfies the condition.

---

### Complex Example

```json
{
  "entity": "article",
  "offset": 0,
  "limit": 10,
  "filters": {
    "and": [
      { "status": { "eq": "published" } },
      {
        "or": [
          { "title": { "eq": "*Go*" } },
          { "excerpt": { "eq": "*distributed*" } }
        ]
      },
      {
        "or": [
          {
            "and": [
              { "author.name": { "eq": "Taymour*" } },
              { "tags": { "contains": "Go" } }
            ]
          },
          {
            "and": [
              { "categories.title": { "eq": "coco" } },
              { "publishedAt": { "gte": "2025-01-01" } }
            ]
          }
        ]
      }
    ]
  },
  "sorts": { "publishedAt": "desc" }
}
```

---

### Sorting

Sorting is applied **before** offset and limit.

```json
"sorts": {
  "title": "asc",
  "publishedAt": "desc"
}
```

Sort keys are applied in the order they appear in the request: documents are sorted by `title`, and documents with the same `title` are sorted by `publishedAt`. Numbers compare numerically, dates chronologically and strings lexicographically. With several sort keys, documents that do not have a sort field come last, and values of different types are ordered numbers, dates, strings, then booleans.

A field gets an index the first time it is sorted or filtered on. The index is built in the background while requests keep working without it (see Indexing).

---

### Pagination Order

Execution order:

1. Load all entities
2. Apply filters
3. Apply sorting
4. Apply offset
5. Apply limit

---

### Field Projection

```json
"fields": "id,title,slug"
```

Only the listed fields are returned. Nested fields are supported.

---

### Count-Only Queries

```json
"countOnly": true
```

Response:

```json
{ "count": 42 }
```

Sorting and projection are ignored.

---

### Caching Behavior

* Query results are cached when API cache is enabled
* Cache keys are deterministic and include filters, sorting (with the order of the sort keys), pagination, fields, `countOnly`, and user context
* If hooks are enabled for an entity, caching is automatically bypassed
* Response header:

```
X-Elysian-Cache: HIT | MISS
```

---

### Errors

An invalid request returns `400` with a JSON body describing the problem:

```json
{ "error": "invalid value for year.eq: expected a string, a number or a boolean" }
```

---

### Notes

* Queries are fully deterministic
* Filters are strict and type-aware
* Unsupported field types never match, and an operator that does not apply to a field's type never matches
* Designed for correctness and debuggability rather than SQL-style ambiguity

---

### Entity Type Creation

ElysianDB allows you to explicitly **declare an entity type and its schema** before inserting any data.
This uses the same schema format and validation rules described in the **Schema API section** of the documentation.

---

#### Endpoint

```http
POST /api/<entity>/create
```

`<entity>` is the name of the entity you want to define (e.g. `books`, `movies`, `users`).

---

#### Request Body

The body must contain a `fields` object describing the schema of the entity.
Two forms are supported:

**Shorthand form:**

```json
{
  "fields": {
    "title": "string",
    "pages": "number"
  }
}
```

**Full form (same structure as manual schemas):**

```json
{
  "fields": {
    "title": { "type": "string", "required": true },
    "pages": { "type": "number", "required": false }
  }
}
```

ElysianDB converts this payload into a **manual schema** for the entity.

---

#### Behavior

A request refused with a `4xx` changes nothing. The type and its schema are saved together: if they cannot be saved, the answer is one of the write errors (see Write errors, including what a `503` or a `507` can leave behind) or `500` `{"error":"Error processing request"}`.

On success:

* The entity type is registered.
* A manual schema is stored for the entity (see Schema API for details).
* Strict schema rules immediately apply for that entity. You can later adjust or replace this schema at any time using `PUT /api/<entity>/schema`.

Example response:

```json
{
  "id": "books",
  "fields": {
    "title": { "type": "string", "required": true },
    "pages": { "type": "number", "required": false }
  },
  "_manual": true
}
```

---

#### Error Handling

`400 Bad Request` is returned when:

* the JSON body is invalid
* the `fields` property is missing or invalid
* the entity type already exists

In all these cases, nothing is created.

---

#### Example Usage

**1) Declare the entity type:**

```bash
curl -X POST http://localhost:8089/api/book/create \
  -H 'Content-Type: application/json' \
  -d '{
    "fields": {
      "title": { "type": "string", "required": true },
      "pages": { "type": "number", "required": false }
    }
  }'
```

**2) Insert a valid book:**

```bash
curl -X POST http://localhost:8089/api/book \
  -H 'Content-Type: application/json' \
  -d '{ "title": "Dune", "pages": 700 }'
```

**3) Invalid insert (missing required field):**

```bash
curl -X POST http://localhost:8089/api/book \
  -H 'Content-Type: application/json' \
  -d '{ "pages": 123 }'
```

---

# Schema API

ElysianDB provides two complementary schema systems: **automatic inference** and **manual strict schemas**, both now supporting **required fields**.

If your application forwards data from its own users to ElysianDB, check it first: accept only the fields and types you expect, and reject everything else. ElysianDB does not know what each of your users is allowed to set.

---

## 1. Automatic Schema Inference

When `api.schema.enabled: true` **and no manual schema exists**, ElysianDB automatically infers the schema from incoming documents.

### How it works

* The **first inserted document defines the initial schema**.
* Each field's type is extracted (`string`, `number`, `boolean`, `object`, `array`).
* Nested objects and arrays are recursively analyzed.
* Inferred fields automatically include:

  * `required = false` when `api.schema.strict = false`
  * `required = true` when `api.schema.strict = true`

### Behavior on subsequent writes

Each write **extends** the inferred schema; it never replaces it:

* **New fields are allowed** and are added to the schema, including fields inside nested objects and arrays of objects. Fields that a document does not contain are kept.
* Creating a document (`POST /api/<entity>` or a transactional write) with a value of another type than the schema is rejected (`expected type string but got number`).
* Writes that are not checked against an inferred schema update the type of the fields they write: partial updates (`PUT`), migrations, sub-entities written through nested `@entity` objects, and imports. The schema always describes the last value written to each field.
* `null` is accepted for any field and does not set its type. A field first seen with `null` takes the type of the first non-null value written later.
* `DELETE /api/<entity>` also removes the inferred schema of the entity. A manual schema is kept.
* If this request fails, or if the server stops while it runs, send the same `DELETE` again before you create the entity again: it also removes the access rights that were left.
* When the stored schema of an entity cannot be read, every request that creates or updates a document of that entity answers `500` and writes nothing. `PUT /api/<entity>/schema` writes a new schema and lets writes through again. `DELETE /api/<entity>` still works when the content of the schema is damaged: it removes the type and that schema, even a manual one. On any other read error, it answers `500` and removes nothing.
* A schema that would be stored deeper than 10000 levels is refused with `400`, by `PUT /api/<entity>/schema` and by the creation of a type. A document too deep for its inferred schema is accepted and leaves the schema unchanged.

This applies whatever the value of `api.schema.strict`. Strict mode (rejecting unknown fields and reporting missing `required` fields) only applies to **manual** schemas: with `strict = true`, inferred fields are recorded as `required = true`, but this flag is only enforced once the schema becomes manual, for example after `PUT /api/<entity>/schema`.

### Example

**Inserted document:**

```json
{"title": "Example", "author": {"name": "Alice"}, "tags": ["go"]}
```

**Inferred schema:**

```json
{
  "id": "articles",
  "fields": {
    "title":   {"type": "string", "required": false},
    "author":  {"type": "object", "required": false, "fields": {
      "name": {"type": "string", "required": false}
    }},
    "tags":    {"type": "array", "required": false}
  }
}
```

(If strict mode was enabled globally, all `required` would be `true`.)

---

## 2. Manual Schema (Strict Mode)

You may explicitly define a schema when creating the entity type with `POST /api/<entity>/create` (see Entity Type Creation), or replace the schema of an existing entity type using:

```
PUT /api/<entity>/schema
```

### Behavior when setting a manual schema

* The schema is saved as an entity inside ElysianDB.
* `_manual: true` marks the schema as user-defined.
* **Strict mode automatically applies for the entity**:

  * No new fields allowed.
  * Missing fields marked `required: true` produce validation errors.

Each field may explicitly define:

```json
{"type": "string", "required": true}
```

### Example manual schema

```
PUT /api/articles/schema
```

Payload:

```json
{
  "fields": {
    "title":     {"type": "string", "required": true},
    "published": {"type": "boolean", "required": false}
  }
}
```

After this, creating a document such as:

```json
{"published": true}
```

will be rejected because `title` is required.

### Updates with a manual schema

`PUT /api/<entity>/<id>` and `PUT /api/<entity>` are partial updates: the body is merged into the stored document, and the **merged** document is validated.

* A body that only contains some fields is accepted, as long as the merged document has the required fields: `{"published": false}` on an existing article keeps its `title`.
* Every field of the body is validated: unknown fields and wrong types are rejected.
* `null` unsets an optional field (it is stored as `null`). `null` on a required field is rejected with `required field cannot be null`.
* Stored fields that the body does not touch are only checked for presence: a document written before a schema change can still be updated.

`null` is also accepted for optional fields when creating a document.

---

## Schema Endpoints

### **GET /api/<entity>/schema**

Returns the current schema (manual or inferred).

Example:

```json
{
  "id": "articles",
  "fields": {
    "title":     {"name": "title", "type": "string",  "required": true},
    "published": {"name": "published", "type": "boolean", "required": false}
  }
}
```

If no schema exists yet:

```json
{"error": "schema not found"}
```

---

### **PUT /api/<entity>/schema**

Defines a new **manual schema** for an existing entity type.

* The entity type must exist: create it first with `POST /api/<entity>/create` or by writing a document. Otherwise the response is `404 {"error":"entity not found"}`.
* Replaces any existing schema.
* `_manual: true` is automatically set.
* Strict mode applies immediately.
* All `required` flags provided in the payload are preserved.

Example response:

```json
{
  "id": "articles",
  "fields": {
    "title":     {"type": "string",  "required": true},
    "published": {"type": "boolean", "required": false}
  },
  "_manual": true
}
```

---

## Summary

| Feature     | Automatic Schema (strict=false) | Automatic Schema (strict=true)          | Manual Schema (strict=true)          |
| ----------- | ------------------------------- | --------------------------------------- | ------------------------------------ |
| Creation    | On first write                  | On first write                          | `POST /create` or `PUT /schema`      |
| Required    | All fields `required=false`     | Recorded as `required=true`, not enforced | Declarative, enforced              |
| Strict mode | No                              | No                                      | Yes                                  |
| New fields  | Allowed, extend the schema      | Allowed, extend the schema              | Rejected                             |
| Type checks | Yes                             | Yes                                     | Yes                                  |
| Best for    | Prototyping                     | Prototyping with type safety            | Production                           |

With `api.schema.strict = false`, a manual schema is not strict: new fields are allowed and added to it, and missing required fields are not reported.

---

## Migrations

The **Migration API** allows you to apply **global data updates** declaratively via REST. It is especially useful for updating or cleaning up fields across all records of an entity.

### Endpoint

```
POST /api/<entity>/migrate
```

Give access to this route to administrators only. Make a backup before you run a migration.

### Supported Actions

| Action | Description                                       |
| ------ | ------------------------------------------------- |
| `set`  | Update one or more fields (supports nested paths) |

### Example: Simple `set` Migration

```bash
curl -X POST http://localhost:8089/api/users/migrate \
  -H 'Content-Type: application/json' \
  -d '[
    { "set": [{ "active": true, "role": "member" }] }
  ]'
```

This updates all `users` documents, setting `active = true` and `role = member`.

### Example: Nested Field Migration

```bash
curl -X POST http://localhost:8089/api/accounts/migrate \
  -H 'Content-Type: application/json' \
  -d '[
    { "set": [{ "profile.city": "Paris", "profile.language": "fr" }] }
  ]'
```

ElysianDB automatically traverses the JSON hierarchy, creating intermediate maps if needed, and updates nested fields like `profile.city` for every record.

### Links in a migration

A path can go through a link: `{ "set": [{ "author.name": "X" }] }` changes the `name` of the linked author and keeps its other fields. The document that holds the link is not changed. A document that has no `author` gets an ordinary object with that field. A path that goes through a list, a `null` or another plain value fails the request with `500`.

* When the linked document does not exist, nothing is written for that path. The migration still answers `200` and logs one `WARN` with the entity and the number of paths skipped.
* To change a link, replace it as a whole: `{ "set": [{ "author": { "@entity": "author", "id": "p2" } }] }`. The linked document is not read or changed, and does not have to exist. Other fields in the object are written to the linked document, as in a nested write.
* `id`, any `@entity` segment, and `id` or `@id` on a link are refused with `400`. A field named `id` in an ordinary object, such as `meta.id`, can be set. A value that turns its own path into a link is refused with `400`.
* The owner of a linked document cannot be changed: `_elysiandb_core_username` through a link, or in an object with `@entity`, is refused with `400`.
* A value or a link that targets a core entity is refused with `403`.
* A value that does not match the manual schema of a linked document is refused with `400`. The document that is migrated is not checked against its own manual schema.

### What a migration guarantees

A migration is not all or nothing. Each document is migrated in its own transaction, and writes made by other requests during the migration are kept. An object in `set` is one operation, even with several fields; a list of objects holds one operation per object, and two `set` entries in the request body are two operations. With several operations, each one is applied to every document before the next one starts: if one fails, the changes already made by the earlier ones stay. The whole body is checked on every document before anything is written. The check looks at each document on its own. A request that replaces a field and also writes inside that field through a link can still fail with `500` after some documents are updated. Check the documents before you send anything again, then send the two changes in two separate requests: if the second one cannot be applied, it is refused before anything is written. A path and its value that would make a document deeper than 10000 levels are refused with `400`. If a migration fails or is interrupted, some documents may already be updated: read the next paragraph before you send it again. Documents created while an operation runs may not be migrated. A document deleted and created again during the migration may be migrated. The migration stops at the first write that the database refuses.

Running the same request again once the cause of a failure is fixed is safe, with two exceptions. A value that creates a nested document without an `id` creates another one each time. A request that replaces a link and also sets a field through that link can change the newly linked document: check the documents before you run it again.

### Expected Response

```json
{
  "message": "Entity 'users' migrated successfully."
}
```

If an entity does not exist or the JSON is malformed, the endpoint responds with a 4xx error and a descriptive message.

### Combined Example

```bash
curl -X POST http://localhost:8089/api/articles/migrate \
  -H 'Content-Type: application/json' \
  -d '[
    { "set": [{ "published": false }] },
    { "set": [{ "tags": ["archived"] }] }
  ]'
```

### Nested Entity Creation (works the same way with update)

ElysianDB supports creating entities that contain **sub-entities** within the same request. When a JSON object includes fields containing other objects with an `@entity` key, those sub-entities are automatically created, linked, and assigned unique IDs if missing.

#### Example

```bash
curl -X POST http://localhost:8089/api/articles \
  -H 'Content-Type: application/json' \
  -d '{
    "title": "Nested Example",
    "authors": [
      {
        "@entity": "author",
        "fullname": "Mister T",
        "status": "writer",
        "job": {
          "@entity": "job",
          "id": "1234567890",
          "designation": "Worker"
        }
      },
      {
        "@entity": "author",
        "fullname": "Alberto",
        "status": "coco",
        "job": {
          "@entity": "job",
          "id": "1234567890"
        }
      }
    ]
  }'
```

This will create:

* an `article` linked to two `author` entities
* the `author` entities themselves, each linked to the same `job`
* the `job` entity if it does not already exist

ElysianDB automatically assigns IDs when missing and replaces nested objects with lightweight references of the form:

```json
{
  "@entity": "author",
  "id": "<uuid>"
}
```

This mechanism also works recursively and supports **arrays of sub-entities**, allowing a document to include multiple nested or shared linked entities.

An update only writes the nested documents that its body contains. A body read with `includes` and sent back contains the linked documents, so it writes them too: send only the fields to change.

A document holds at most 8,192 distinct references, and the path to each one, its field names joined by dots, is at most 128 bytes. Beyond these limits, the write is answered `400` `{"error":"too many references"}` or `{"error":"reference path too long"}`.

In `user` mode, nested documents follow the same permissions as the others: `create` on the type of each document to create, and `update`, or `owning_update` on a document the user owns, for each document to update. If one of them is not allowed, the whole request is answered `403` and nothing is written. The server sets the owner of the nested documents it creates. A link that only holds `@entity` and `id` needs no permission on its target.

A request can hold the same nested document several times, in one document or in several documents of a list. For example, read two books of the same author with `includes`, change the name of the author in the first book, and send both books back. The answer is `200`, but only one value of each field is kept, and it may not be the one you changed. To change a linked document, update it directly (`PUT /api/author/a1`). To change the books, send only their `id` and the fields that changed. If you must send nested documents, send each one once, and plain links everywhere else.

### Query Parameters

* `countOnly` — If true, returns only the count
* `limit` — Max number of items to return
* `offset` — Number of items to skip
* `search` — Case-insensitive search in the string values of the document, nested values included (see Search below)
* `sort[field]=asc|desc` — Sort results (builds index automatically) and works with nested fields or entities
* `filter[field][op]=value` — Filter results by field
* `fields=title,slug` — Return only selected fields
* `includes=author,author.category` — Includes sub-entities

Filters, `search` and pagination combine: the documents that match every filter **and** the search are selected first, then `offset` and `limit` are applied.

### Search

* `search=zebra` matches documents where any string value contains `zebra`, whatever the case (`Zebra crossing` matches).
* If the value contains `*`, it is a glob matched against whole string values: `search=Zeb*` matches values that start with `Zeb`, `search=*ing` values that end with `ing`.
* Only the content of the document is searched. `id` keys (including the `id` of a reference), `@entity` markers and core fields such as the owner field `_elysiandb_core_username` are skipped, at any depth. Use `filter[id][eq]=...` to look up a document by id. `eq` is not an exact comparison: see [CRUD Operations](#crud-operations) for how to read a document by its exact `id`.
* Documents expanded with `includes` are searched too, with the same rules: `search=scott&includes=directors` matches a film whose included director is named `Ridley Scott`, while `search=scott` alone does not match a reference such as `{"@entity":"director","id":"ridley-scott"}`.

### Filtering Operators

Filters follow the same rules as the Query API. Nested paths traverse objects and arrays, including included sub-entities: `filter[categories.title][eq]=coco` matches if **any** element satisfies the condition. An entity that does not have the filtered field, or has it set to `null`, does not match, whatever the operator.

| Operator       | Strings                                  | Numbers / dates      | Arrays                                      |
| -------------- | ---------------------------------------- | -------------------- | ------------------------------------------- |
| `eq`           | Equals, `*` glob, case-insensitive       | Equals               | Same items as the comma-separated list      |
| `neq`          | Not equals, `*` glob, case-insensitive   | Not equals           | —                                           |
| `lt` / `lte`   | Lexicographic comparison                 | Less than (or equal) | —                                           |
| `gt` / `gte`   | Lexicographic comparison                 | Greater than (or equal) | —                                        |
| `contains`     | Contains the substring, case-insensitive | —                    | Has an item equal to the value              |
| `not_contains` | Does not contain the substring           | —                    | Has no item equal to the value              |
| `all`          | —                                        | —                    | Has every value of the comma-separated list |
| `any`          | —                                        | —                    | Has at least one value of the list          |
| `none`         | —                                        | —                    | Has none of the values of the list          |

* Dates (`2024-05-01` or RFC 3339) compare chronologically when both sides are dates; otherwise the values compare as strings. `contains` also works on dates, as strings.
* `contains` and `not_contains` look for the whole value: `filter[tags][contains]=Smith, John` matches the item `Smith, John`. Only `eq`, `all`, `any` and `none` split their value on commas.
* Booleans support `eq` and `neq`.
* An operator marked `—` never matches for that type.

### Includes and Nested Filters

ElysianDB supports **relationship expansion** via the `includes` query parameter. It allows loading linked entities directly within query results.

#### Example


```bash
curl "http://localhost:8089/api/articles/123?includes=author,author.job"
```

Or

```bash
curl "http://localhost:8089/api/articles?includes=author,author.job"
```

This expands nested linked entities recursively:

```json
[
  {
    "id": "a1",
    "title": "Example",
    "author": {
      "id": "u1",
      "fullname": "Alice",
      "job": {
        "id": "j1",
        "designation": "Writer"
      }
    }
  }
]
```

#### Filtering on Included Entities

Filters can reference sub-entity fields whether `includes` are provided or not.

```bash
curl "http://localhost:8089/api/articles?includes=author&filter[author.fullname][eq]=Alice"
```

Nested filters are supported to any depth:

```bash
curl "http://localhost:8089/api/posts?includes=author,author.job&filter[author.job.designation][eq]=Writer"
```

Using `includes=all` expands all linked entities recursively.

---

## Authentication

ElysianDB supports optional authentication to protect all REST and KV endpoints. Three modes are available: `basic`, `user` and `token`.
When you boot ElysianDB on a data folder that has no account, a default user (username: "admin", password: "admin") is created.

### Default admin password

The `admin` / `admin` pair is only accepted from the machine that runs ElysianDB, at a local address: a client connected through the loopback address (`127.0.0.1` or `::1`), without a reverse proxy in between. Over HTTP, the address it asks for (the `Host` header) must also be local: `localhost`, `127.x.x.x` or `[::1]`, with or without a port. Otherwise, the login fails as with a wrong password. Change the default password before you put a proxy in front of ElysianDB, and set the proxy up as shown in [Reverse proxy](#reverse-proxy). While the default password is in use, ElysianDB prints a warning at startup.

To log in remotely, change the password first: from the Admin UI opened on the machine itself (or through an SSH tunnel), or stop the server and run `elysiandb change-password`. You can also choose the initial password: when the `ELYSIANDB_ADMIN_PASSWORD` environment variable is set at the first start, the `admin` account is created with its value instead of `admin`. The variable is only read when the account is created; changing it later has no effect.

```bash
ELYSIANDB_ADMIN_PASSWORD='a-long-password' elysiandb --config elysian.yaml
```

### Missing or damaged admin account

If accounts exist but `admin` is missing, for example after damage or a restore, ElysianDB does not create it again by itself. With `basic` or `user` authentication, it refuses to start: restore a backup, or start once with `ELYSIANDB_ADMIN_PASSWORD` set to at least 8 characters. The other accounts keep their passwords and permissions. When accounts exist, `admin` is missing, `ELYSIANDB_ADMIN_PASSWORD` is set and ElysianDB cannot write the `admin` account, for example because the disk fails, it does not start. Check the disk, the free space and the permissions of the data folder, then start again. Once `admin` is created again, remove `ELYSIANDB_ADMIN_PASSWORD`.

If the `admin` account is damaged, or if the accounts cannot be read, ElysianDB does not create it again by itself, even with `ELYSIANDB_ADMIN_PASSWORD`. With `basic` or `user` authentication, it logs an `ERROR` and refuses to start, and `create-user`, `delete-user` and `export-legacy` refuse to run. One exception: with `basic` authentication and `store.memory.limitMB` set, if `admin` can be read and only other accounts cannot, ElysianDB logs an `ERROR` and starts. Requests that need one of these accounts fail with an error. These commands and `change-password` still refuse to run as long as the accounts cannot be read. In the other modes, it logs the error and starts. Stop ElysianDB and copy the data folder first. If the account is damaged, run `elysiandb change-password` for `admin`: the account is written again with the new password, its role is `admin` and its sessions are closed. `change-password` needs `basic` or `user` authentication: in the other modes, switch to one of them first. With Docker, stop and remove the container, run `docker run --rm -it -v elysian-data:/data -v "$(pwd)/elysian.yaml:/app/elysian.yaml:ro" taymour/elysiandb:latest change-password`, then start the server again. If the accounts cannot be read, `change-password` refuses to run too: check the disk and the permissions of the data folder and try again. If it still fails, restore a backup with `elysiandb restore <file>`. With `basic` or `user` authentication, a restore of an archive whose `admin` account has no password or no role completes and logs the same `ERROR`: set a new password for `admin` as above.

### Configuration

Enable authentication in your `elysian.yaml`, under `security`:

```yaml
security:
  authentication:
    enabled: true
    mode: basic   # basic, token or user
```

If `enabled` is false, all endpoints are publicly accessible.

When `enabled` is true, `mode` must be `basic`, `token` or `user` (case does not matter). Any other value, or a missing `mode`, stops ElysianDB at startup with an error.

When using `token` mode, define a token:

```yaml
security:
  authentication:
    enabled: true
    mode: token
    token: my-secret-token
```

The `authentication` block must be nested under `security`. Written at the root of the file, it is ignored (authentication stays disabled) and a warning about the unknown key is printed at startup.

`GET /health` never requires credentials, so the Docker `HEALTHCHECK` and the liveness probes of orchestrators can use it in every mode. It returns `200` with an empty body. `GET /ready` never requires credentials either, and is the route for load balancers and readiness probes (see Health and readiness).

---

## User Management (Basic Auth)

When running in `basic` mode, users are stored in a core entity.
Passwords are hashed with bcrypt after combining them with a server-generated secret stored in `users.key`, created at the first start.

---

## Client Usage

### Basic Authentication

All requests must include an `Authorization` header:

```
Authorization: Basic base64(username:password)
```

Example for `admin:secret`:

```
Authorization: Basic YWRtaW46c2VjcmV0
```

### Token Authentication

When using token mode:

```
Authorization: Bearer your-token
```

Example:

```
Authorization: Bearer my-secret-token
```

### curl Examples

Basic auth:

```bash
curl -u admin:secret http://localhost:8089/api
```

token auth:

```bash
curl -H "Authorization: Bearer my-secret-token" http://localhost:8089/api
```

---

## Error Handling

If authentication fails, the server returns:

```
401 Unauthorized
```

Requests without authentication headers are rejected when authentication is enabled, except `GET /health` and `GET /ready`.

After repeated failed logins, the server answers `429 Too Many Requests` with a `Retry-After` header (in seconds) instead, even for correct credentials, until the delay is over. See Failed logins below.

---

## Security Notes

* Passwords are never stored in plaintext
* Hashing is done using bcrypt
* A per-instance secret key is used as part of the hashing process
* Keep a copy of `users.key`. If it is lost while accounts exist, no password can be verified, and in `basic` and `user` modes ElysianDB does not start: put the file back, or restore a backup. Without any copy, stop the server, run `openssl rand -hex 512 > users.key` in the data folder, then set a new password for each account with `elysiandb change-password`.
* `GET /api/export` contains no password hashes: accounts and ACLs are left out of it
* A backup archive holds `users.key` and the password hashes: store it like the data folder (see Backup and Restore)
* In `token` mode, anyone with the token can fully access the API
* The token is compared in constant time
* `GET /config` never returns secrets: the token is replaced with `***`
* Passwords set through the API, the Admin UI or the command line must be at least 8 characters long
* Usernames have 1 to 128 characters, without spaces, control characters or `/`
* `users.key`, `sessions.json`, the data files and the recovery logs are readable by their owner only (`0600`). Files of an existing store folder are switched to `0600` when ElysianDB starts
* Every failed login is logged with the username and the client address

### Failed logins

Failed logins are counted per client address, for the Admin UI login, Basic authentication and the TCP `AUTH` command alike:

* after 5 failures for the same account from the same address, or 20 failures for any accounts from the same address, the next attempts get `429` (`ERR invalid credentials` over TCP) during a delay;
* the delay starts at 1 second and doubles with each new failure, up to 15 minutes;
* a successful login clears the count for that account and address; counts are forgotten 15 minutes after the last failure.

Other addresses are not affected. Behind a reverse proxy, declare it in `server.http.trustedProxies` so that each client is counted on its own address (see Reverse proxy below).

### Session cookie

In `user` mode, `POST /api/security/login` sets an `edb_session` cookie (`HttpOnly`, `SameSite=Strict`, valid 24 hours), unless the request contains `"token": true`. A session token is valid 8 hours (see Calling ElysianDB from a site on another domain). The cookie is marked `Secure` only when the request reached ElysianDB over HTTPS, or through a proxy that sends `X-Forwarded-Proto: https`. Over plain HTTP, for example on a LAN address or a Docker service name, browsers would otherwise drop the cookie.

Sessions are stored in `sessions.json` in the store folder, which only holds a hash of each session ID. A session ends:

* when it expires, or when its user logs out;
* when its account is deleted, or its role changes;
* when the password of its account changes. When users change their own password, the session they used for it stays open and their other sessions end.

When the disk is completely full, `POST /api/security/login` answers `500`: free some space on the server first.

If logging out answers `507` or `503`, the session is closed, but it could be accepted again after a restart, until it expires (24 hours at most). Once the disk is repaired, log in again before restarting the server, or change the password.

### Calling ElysianDB from a site on another domain
The session cookie only works on the same site. From another domain, for example a site hosted on Vercel, log in with `"token": true` and send the session token in the `Authorization: Bearer` header. The answer is `{"username":"ana","role":"admin","token":"edbs_…","expires_at":1766570400}` (`expires_at` in Unix seconds). The session token is valid for 8 hours. It only exists in `user` mode, and it is not the instance token of `token` mode.

**Only use this for administrators who type their own password. Never use it to serve visitors.** In this version, only administrator accounts can log in, and an administrator can read, change and delete the whole database. A password or a token placed in the code of a site is visible to every visitor.

1. Before you put a proxy in front of ElysianDB, change the default `admin` password (see Default admin password).
2. Configure ElysianDB with the exact origin of the site, not `"*"`.
```yaml
store:
  folder: /data
server:
  http:
    enabled: true
    host: 127.0.0.1
    port: 8089
    trustedProxies: ["127.0.0.1"]
    cors:
      allowedOrigins: ["https://my-app.vercel.app"]
security:
  authentication:
    enabled: true
    mode: "user"
```
3. Put an HTTPS reverse proxy in front of ElysianDB, for example with Caddy:
```
db.example.com {
    reverse_proxy 127.0.0.1:8089
}
```
Caddy sends `X-Forwarded-For` by default. With nginx, add the `proxy_set_header` lines shown in Reverse proxy below.
4. Call the API from the page:
```js
const api = "https://db.example.com";
let token = null;

async function call(method, path, body) {
  const headers = {};
  if (body) headers["Content-Type"] = "application/json";
  if (token) headers.Authorization = `Bearer ${token}`;
  const res = await fetch(api + path, { method, headers, body: body && JSON.stringify(body) });
  const text = await res.text();
  if (res.status === 401) token = null;
  if (!res.ok) throw new Error(`ElysianDB answered ${res.status} ${text}`);
  return text ? JSON.parse(text) : null;
}

async function login(username, password) {
  const session = await call("POST", "/api/security/login", { username, password, token: true });
  if (!session.token) throw new Error("this server has no session token");
  token = session.token;
}

async function example(username, password) {
  await login(username, password);
  await call("POST", "/api/books", { title: "Dune" });
  const books = await call("GET", "/api/books");
  await call("POST", "/api/security/logout");
  token = null;
  return books;
}
```

* Check that the answer holds `token`: a server that does not support it answers `200` without it.
* Read `role` in the login response. Do not assume that a successful login means an administrator.
* Keep the token in memory, not in `localStorage` or in a URL. Any script that runs in the page can use it: only load scripts you trust.
* If a token is stolen, log in again and change the password of the account from that new session: its other sessions end. Then remove the administrators and hooks you do not recognize, and change the password of every other account: a backup holds all the data and the password hashes.

| What the page sees | What to check |
| --- | --- |
| `401` | Wrong password, account that is not an administrator, or session ended: log in again. |
| `403` | The account does not have the right to do this |
| `429` | Too many failed logins: wait before trying again. The page cannot read `Retry-After` |
| Request blocked by the browser | The origin is missing from `allowedOrigins`, the database is called over `http`, or ElysianDB answered without CORS headers (see CORS below) |

### Reverse proxy

When ElysianDB runs behind a reverse proxy, every request comes from the proxy address. List the proxies in `server.http.trustedProxies` (addresses or CIDR ranges):

```yaml
server:
  http:
    trustedProxies: ["127.0.0.1", "10.0.0.0/8"]
```

For a request coming from a listed proxy, the client address is read from `X-Forwarded-For`: it is the last address of the header that is not a listed proxy. When the proxy sends no `X-Forwarded-For`, the client address is read from `X-Real-IP`. The proxy must append the client address to that header, for example with nginx:

```nginx
location / {
    proxy_pass http://127.0.0.1:8089;
    proxy_set_header Host $http_host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Real-IP $remote_addr;
}
```
 Without `trustedProxies`, ElysianDB ignores `X-Forwarded-For`, and every client of the proxy shares the proxy address for failed logins. A request that carries a forwarding header (`X-Forwarded-For`, `X-Real-IP` or `Forwarded`) never counts as coming from the local machine, so the default admin password is refused through a proxy that is not listed. Requests from an address listed in trustedProxies never count as local.

Without authentication, ElysianDB also checks the name in the `Host` header it receives (see Allowed hosts). A proxy that sends a local name or an IP address, such as `127.0.0.1:8089`, is accepted. A proxy that keeps the public name needs that name in `server.http.allowedHosts`.

### HTTP response headers

HTTP responses carry `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY` and `Referrer-Policy: no-referrer`, except those sent before routing, such as the `204` to an `OPTIONS` request and the `403` for a refused host name or a refused cross-origin write.

* API responses also carry `Content-Security-Policy: default-src 'none'; frame-ancestors 'none'` and, unless the route sets its own, `Cache-Control: no-store`.
* Admin UI responses (`/admin`) carry a `Content-Security-Policy` that only allows scripts, styles, fonts, images, workers and requests from ElysianDB itself. The Admin UI loads nothing from other sites, the script editor of the hooks page included.

### CORS

Browsers only let pages from another origin call the HTTP API when that origin is allowed:

```yaml
server:
  http:
    cors:
      allowedOrigins: ["https://app.example.com", "http://localhost:5173"]
```

For an allowed origin, responses include `Access-Control-Allow-Origin` (the request origin), `Access-Control-Allow-Credentials: true`, and the allowed headers and methods. Other origins get no CORS header, so the browser blocks the response.

A write that the server refuses because it cannot write to disk (`503` or `507`) is sent without CORS headers: the browser reports a blocked request, and your page cannot read the status or `Retry-After`. The write may still have been applied: read the document again before you retry. If reads work but writes fail this way, check the server logs. Other errors can also arrive without CORS headers: an unknown address (`404`), a request that is malformed or too large (`400`, `413`, `431`), a busy server (`503`), or a write that ElysianDB cannot store (`400`, `500`).

Browser requests that change data (any method other than `GET`, `HEAD` and `OPTIONS`) from a page of another origin are refused with `403 {"error":"cross-origin request rejected"}`, unless that origin is allowed. ElysianDB recognizes them from the `Sec-Fetch-Site` and `Origin` headers that browsers add; a page on another port or another subdomain of the same site counts as another origin.

The list is empty by default: only same-origin pages, such as the Admin UI served at `/admin`, can call the API from a browser. `"*"` allows every origin, with credentials, which lets any website send requests with the session cookie of a logged-in user: only use it for local development. Clients that are not browsers (servers, scripts, mobile apps) send neither header and are not affected by CORS or by this check.

### Allowed hosts

When authentication is disabled, `server.http.allowedHosts` lists the host names by which a request may reach the HTTP server:

```yaml
server:
  http:
    allowedHosts: ["db.example.com"]
```

The name checked is the one of the `Host` header, without its port.

These are accepted without being listed:

* requests without a `Host` header;
* IP addresses;
* names without a dot, such as `localhost` or a Docker service name;
* names that end in `.localhost`, `.local`, `.internal`, `.svc`, `.lan`, `.test` or `.home.arpa`.

Without authentication, names with a dot that are not local names, such as `elysiandb.myproject_default` in Docker or `db.default` in Kubernetes, must be listed: `allowedHosts: ["db.default"]`.

An entry is a host name or an IP address, compared without regard to case, port or final dot. `"*"`, with its quotes, accepts every host. ElysianDB does not start with an entry that holds a scheme, a port, a path or a wildcard such as `*.example.com`, nor with `allowedHosts:` without a value: write `[]`.

`[]` accepts only the names above. When the key is not set, the check only runs if `server.http.host` is a loopback address (`localhost`, `127.x.x.x` or `::1`); on any other address every host is accepted, and the startup warning about disabled authentication says which line to add. When authentication is enabled, the key is ignored.

A request for another name is answered `403` `{"error":"this host name is not allowed: add it to server.http.allowedHosts, or enable security.authentication"}` and does nothing; an `OPTIONS` request is still answered `204`. `/health` and `/ready` answer every host.

A site on another domain that calls a database without a password by a real domain name needs both settings: the address of the site in `allowedOrigins`, and the name of the database in `allowedHosts`. At most one refused name a minute is written in the log.

Four setups without authentication need the name in `server.http.allowedHosts`:

* the Docker image, whose file sets `allowedHosts: []`, called by a real domain name or by `name.namespace`: mount your own file with `allowedHosts: ["db.example.com"]`, or `allowedHosts: ["db.default"]`;
* an older configuration file that listens on a loopback address, behind a proxy or a tunnel that keeps the public name: add `allowedHosts: ["db.example.com"]`;
* an older configuration file that listens on a loopback address, called by a name with a dot that is not a local name and that the hosts file points to this machine: add `allowedHosts: ["db.example.com"]`;
* `elysian.yaml`, which sets `allowedHosts: []`, with authentication turned off by hand, called by a real domain name: set `allowedHosts: ["db.example.com"]`.

When `http` is written on one line, add the key inside the braces, as in `http: { enabled: true, host: 127.0.0.1, port: 8089, allowedHosts: ["db.example.com"] }`: a line added below such a line is not valid YAML.

### Admin-only routes in user mode

In `user` mode, routes that act on the whole database, the configuration or entity schemas require an admin session. Other users get `403`. In `basic` and `token` modes, these routes still accept any valid credentials. The same applies to TCP commands (see TCP Protocol).

| Method                 | Path                                           |
| ---------------------- | ---------------------------------------------- |
| `GET`, `PUT`, `DELETE` | `/kv/{key}`, `/kv/mget`                        |
| `POST`                 | `/save`, `/reset`                              |
| `GET`                  | `/stats`, `/config`, `/api/export`, `/api/backup` |
| `POST`                 | `/api/import`, `/api/restore`, `/api/<entity>/migrate` |
| `POST`                 | `/api/<entity>/create`                         |
| `PUT`                  | `/api/<entity>/schema`                         |
| `DELETE`               | `/api/<entity>`                                |

Document routes (`/api/<entity>`, `/api/<entity>/<id>`, `/api/query`, transactions) are checked per document with ACLs instead.

---

## User Management API

The User Management API allows you to manage application users when authentication is enabled in `user` mode. These endpoints are primarily intended for the Admin UI but can also be consumed programmatically.

All endpoints except login are protected and require the session of an **admin** user. Login is also limited to admin users: regular users cannot open a session in `user` mode.

---

## Authentication Requirements

These endpoints are available only if:

```yaml
security:
  authentication:
    enabled: true
    mode: "user"
```

Requests must include a valid session cookie, or a session token.

---

## Endpoints

The account name in an address, here and under `/api/acl/<user_name>`, is percent-decoded once: write `%` as `%25`. A name that cannot be decoded into a valid username is used as written. If decoding changes the name and an account is named exactly as written in the address, the request answers `409 Conflict` and changes nothing. When two accounts clash this way, for example `bob#1` and `bob%231`, stop ElysianDB and use `elysiandb change-password` or `elysiandb delete-user`: both take the name as you type it.

The commands `delete-user` and `change-password` read only the first word of the name you type: typing `bob smith` acts on the user `bob`. A user name that contains a space cannot be reached, by a command or by the API.

### List Users

```
GET /api/security/user
```

Returns the list of all users.

**Authorization**

* Admin only

**Response** `200 OK`

```json
{
  "users": [
    { "username": "admin", "role": "admin" },
    { "username": "john", "role": "user" }
  ]
}
```

**Errors**

* `403 Forbidden` if the current user is not an admin

---

### Get User by Username

```
GET /api/security/user/{user_name}
```

Returns a single user.

**Authorization**

* Admin only

**Response** `200 OK`

```json
{
  "username": "john",
  "role": "user"
}
```

**Errors**

* `403 Forbidden` if access is not allowed
* `404 Not Found` if the user does not exist

---

### Create User

```
POST /api/security/user
```

Creates a new user.

**Authorization**

* Admin only

**Request Body**

```json
{
  "username": "alice",
  "password": "alice-password",
  "role": "user"
}
```

The username has 1 to 128 characters, without spaces, control characters or `/`. The password has at least 8 characters. The role is `admin` or `user` (`user` when omitted).

**Response** `200 OK`

**Errors**

* `403 Forbidden` if the current user is not an admin
* `400 Bad Request` if the body is invalid, or the username, password or role does not follow the rules above
* `409 Conflict` if a user with this username already exists
* `404 Not Found` if creation fails

---

### Change User Role

```
PUT /api/security/user/{user_name}/role
```

Changes the role of a user.

**Authorization**

* Admin can change any role, including their own

**Request Body**

```json
{
  "role": "user" // or admin
}
```

**Response** `200 OK`

**Errors**

* `403 Forbidden` if access is not allowed
* `400 Bad Request` if the body is invalid or the role is not `admin` or `user`
* `404 Not Found` if the user does not exist
* `409 Conflict` if the change would leave no admin user (`{"error":"at least one admin user must remain"}`)

---

### Delete User

```
DELETE /api/security/user/{user_name}
```

Deletes a user.

**Authorization**

* Admin can delete any user, except the default `admin` user and the last admin user

**Response** `200 OK`

**Errors**

* `403 Forbidden` if access is not allowed, or for the default `admin` user (`{"error":"the default admin user cannot be deleted"}`)
* `404 Not Found` if the user does not exist
* `409 Conflict` for the last admin user (`{"error":"at least one admin user must remain"}`)
* `503 Service Unavailable` if the account or one of its access rights cannot be read from disk (`{"error":"the account could not be read: nothing was deleted, check the disk and try again, or restore a backup"}`). An account whose content is read but is damaged or incomplete can be deleted, with its sessions and access rights. Before you delete an unreadable account, check whether a backup still holds it.

---

## Security Rules Summary

| Action                | Admin                                  | Regular User |
| --------------------- | -------------------------------------- | ------------ |
| List users            | Yes                                    | No           |
| View another user     | Yes                                    | No           |
| View self             | Yes                                    | No           |
| Create user           | Yes                                    | No           |
| Change own password   | Yes                                    | No           |
| Change other password | Yes                                    | No           |
| Change a role         | Yes, if an admin remains               | No           |
| Delete user           | Yes, except `admin` and the last admin | No           |

Accounts, ACLs and hooks have no ACL of their own: every admin can manage all of them.

---

## Notes

* Passwords are never returned by the API
* Passwords are hashed using bcrypt with a server-side secret
* All responses are JSON
* `X-Elysian-Version` is sent on responses to requests that passed authentication, and on every API response when authentication is disabled. `/health`, `/ready`, `/api/security/login`, and `/metrics` when it is read with the Prometheus token, do not send it. Administrators can read the version from `GET /monitoring/overview`, and from `GET /stats` when `stats.enabled` is set.

---

## Access Control Lists (ACL)

ElysianDB provides a built-in ACL system to control access to entities at the API level.

### Activation

ACLs are enforced only when authentication is enabled and running in `user` mode:

```yaml
security:
  authentication:
    enabled: true
    mode: "user"
```

If authentication is disabled, all operations are allowed.

---

### Core Principle

Permissions are evaluated per **(user, entity)** pair.

Each ACL entry defines which actions a given user can perform on a specific entity.
If no ACL exists for a user/entity pair, access is denied by default.

---

### Permissions

Global permissions:

* `create`
* `read`
* `update`
* `delete`

Owning permissions (apply only to documents owned by the user):

* `owning_read`
* `owning_update`
* `owning_delete`

The ACL API also returns `owning_write`, granted by default. It is kept for compatibility and is not evaluated: creating documents requires `create`.

Ownership is determined using the internal field:

```
_elysiandb_core_username
```

In `user` mode, ElysianDB sets this field to the current user when a document is created (REST or transaction), whatever the payload contains. It is returned with the document in API responses, so clients can show who owns a document, and it is read-only for users that only have owning permissions.

---

### Evaluation Rules

* **Create**: allowed if `create` is granted

  * a document sent with the `id` of an existing document replaces it, so the update rules below also apply
  * the owner is always the current user, whatever the payload contains
  * for an entity type that does not exist yet, the user's role defaults apply: admins can create it, regular users cannot
* **Read**:

  * allowed if `read`
  * otherwise allowed only if `owning_read` and `_elysiandb_core_username == current user`
* **Update**:

  * allowed if `update`
  * otherwise allowed only if `owning_update` and the stored document belongs to the current user; the owner field cannot be changed
* **Delete**:

  * allowed if `delete`
  * otherwise allowed only if `owning_delete` and ownership matches

A document that cannot be read has no known owner: only `delete` allows deleting it, `owning_delete` does not.

For list queries, results are automatically filtered to only include readable documents.

---

### Default Permissions

* **Admin**: all permissions granted
* **Regular user**: only owning permissions granted

ACLs are generated automatically for all users and entities (after a REST create, an entity type creation, an import, a restore or a transaction commit) and can be reset to their default state at any time.

Core entities (`_elysiandb_core_user`, `_elysiandb_core_acl`, `_elysiandb_core_hook`, `_elysiandb_core_schema`) have no ACL. `PUT /api/acl/<user_name>/<entity>` and `PUT /api/acl/<user_name>/<entity>/default` on them return `400 {"error":"core entities have no ACL: users, ACLs and hooks are managed by admin users only"}`: an admin cannot be restricted on accounts, ACLs or hooks.

---

### Security Model

* Default deny if no ACL is found
* No implicit access
* Ownership checks are enforced at read, update, and delete time
* ACL logic applies uniformly across REST and transactional operations


---

## Admin UI

ElysianDB includes an optional, built‑in **Admin UI** that allows you to visually inspect, browse, and manage your data, entity types, schemas, and configuration.

The Admin UI is served directly by the ElysianDB HTTP server and requires no external frontend stack once built.

The first start creates an `admin` account with the password `admin`, or with the value of `ELYSIANDB_ADMIN_PASSWORD` when it is set. The default password only works from the machine that runs ElysianDB, for example at `http://localhost:8089/admin`: log in there, or through an SSH tunnel, and change it from the Users page before opening the Admin UI from another machine (see Default admin password).

The admin UI only manages entity names and document ids that a browser sends unchanged in an address. It refuses an empty name, `.`, `..` and their encoded forms such as `%2e`, and any name with a space, a control character, `/`, `\`, `#`, `?`, `"`, `<`, `>`, `^`, a backtick, `{`, `}` or a character outside plain ASCII; some browsers, Chrome among them, also refuse `|`. The REST API does not decode entity names and document ids: a document whose id holds `/`, `#`, `?`, or a character that the client percent-encodes, such as a space or an accented letter, cannot be read, updated or deleted at `/api/<entity>/<id>`. It can still be read with a filter on `id`, and `PUT /api/<entity>` with a list, which takes ids from the body, can still update it. No route deletes it on its own. Account names are encoded by the admin UI, except that it refuses a name that the server would not decode: one that needs encoding and contains a space, a control character or `/`, or is longer than 128 bytes. When the Admin UI saves or restores the access rights of an account, it skips an entity type whose name it refuses, goes on with the others, and names the skipped types.

---

## Enabling the Admin UI

To activate the Admin UI, make sure the following configuration is set in your `elysian.yaml`:

```yaml
adminui:
  enabled: true

security:
  authentication:
    enabled: true
    mode: "user"   # required for Admin UI
```

The Admin UI **requires** authentication to be enabled and must run in `user` mode.

---

## ️ Building the Admin UI

Before starting the server, build the UI assets using:

```bash
make build-admin
```

This compiles the React Admin interface into `adminui/dist`. The next build of the binary (`make build`) embeds these assets; to embed a build from another folder, set `ELYSIANDB_ADMINUI_DIST` to that folder when building.

Whenever you change the Admin UI frontend code, rebuild it, rebuild the binary and restart the server.

If the binary was built without the UI assets, `/admin` answers `404` and a warning is printed at startup when `adminui.enabled` is true. The official Docker image always contains the Admin UI (see Docker).

---

## Accessing the Admin UI

Once enabled and built, start ElysianDB normally:

```bash
elysiandb server
```

Then open:

```
http://localhost:8089/admin
```

You will be prompted to log in with your configured credentials. From another machine, the default `admin` password is refused: use a changed password (see Default admin password). After repeated failed logins from the same address, logging in fails until the delay is over, even with the right password (see Failed logins).

The Admin UI provides:

* A dashboard showing instance information
* Entity type listing and creation
* Schema browsing and editing
* Data browsing with pagination, filters, and search
* Automatic forms for CRUD operations
* Live introspection of your datastore

---

## Languages

The Admin UI is available in:

| Code | Language            |
|------|---------------------|
| `en` | English (default)   |
| `fr` | French              |
| `es` | Spanish             |
| `zh` | Simplified Chinese  |
| `de` | German              |
| `ja` | Japanese            |
| `ko` | Korean              |
| `pt` | Portuguese (Brazil) |
| `nl` | Dutch               |

On the first visit, it follows the browser language and falls back to English when that language is not supported. Only the primary language is used: `zh-TW` and `zh-HK` get Simplified Chinese, and `pt-PT` gets Brazilian Portuguese. The language can be changed at any time from the selector on the login page or in the navigation bar, and the choice is remembered by the browser.

Translations live in `adminui/src/i18n/locales/`, with one JSON file per language. To add a language, add its file there, register it in `adminui/src/i18n/translate.js` and `adminui/src/i18n/languages.js`, then run the Admin UI tests, which check that every language defines exactly the same keys and placeholders as English.

---

## Authentication Requirements

The Admin UI only works when:

* `security.authentication.enabled = true`
* `security.authentication.mode = "user"`

This mode uses a **session-based login** dedicated to the Admin UI.

---

## Development Workflow

For local development:

```bash
# Rebuild the UI
make build-admin

# Rebuild the binary, which embeds it, and run the server
make build && ./elysiandb server
```

If you wish to work on the frontend separately, you can use the Vite dev server, but the Admin UI in production always uses the embedded build.

Run the Admin UI tests with:

```bash
cd adminui && npm test
```

---

## Summary

To enable and test the Admin UI:

1. Set in `elysian.yaml`:

   * `adminui.enabled = true`
   * `security.authentication.enabled = true`
   * `security.authentication.mode = "user"`
2. Run `make build-admin`, then `make build`
3. Start the server
4. Visit `http://localhost:8089/admin`

The Admin UI gives you a full graphical interface to interact with ElysianDB without writing any API calls manually.

---

## Hooks

ElysianDB provides a built-in **hooks system** that allows you to execute custom logic on entities during their lifecycle. Hooks are designed to enrich, transform, or filter data dynamically without modifying stored documents.

Hooks are supported on **read operations** and can run at two different stages: **before filtering (`pre_read`)** and **after loading (`post_read`)**.

---

### Activation

Hooks are disabled by default and must be explicitly enabled in the configuration:

```yaml
api:
  hooks:
    enabled: true
```

When disabled, hooks are completely bypassed and introduce zero overhead.

---

### Core Concepts

* Hooks are stored as a **core entity** (`_elysiandb_core_hook`)
* Hooks are scoped per **entity type**
* Multiple hooks can exist for the same entity and event
* Hooks are executed **in priority order (highest first)**
* Hooks can be individually enabled or disabled
* Hooks may optionally **bypass ACL checks** when querying other entities

Hooks do **not** persist changes back to storage. They only affect query processing or the API response.

---

### Supported Events

| Event       | Description                                                                  |
| ----------- | ---------------------------------------------------------------------------- |
| `pre_read`  | Executed after initial filtering and before final in-memory filtering        |
| `post_read` | Executed after an entity or list item is fully loaded and ready for response |

---

### Hook Execution Model

Hooks are executed by talos, the JavaScript engine embedded in ElysianDB.
Each hook must define a function matching the event name.

#### `pre_read`

```javascript
function preRead(ctx) {
  return ctx.entity
}
```

`pre_read` hooks are executed **per entity** after the initial query has been resolved. They may add or modify **virtual properties** which can then be used by a second filtering pass.

#### `post_read`

```javascript
function postRead(ctx) {
  return ctx.entity
}
```

`post_read` hooks are executed after all filtering has completed and just before the response is returned.

The return value is ignored in both cases; mutations are applied directly on `ctx.entity`. `ctx.entity` is a copy of the stored document: changes, nested objects included, only reach the response and are never saved.

A script that runs for more than 2 seconds is stopped: the error is logged and the document is returned with the changes made so far.

---

### Hook Context (`ctx`)

The `ctx` object exposes:

| Property                 | Description                               |
| ------------------------ | ----------------------------------------- |
| `entity`                 | The current entity object being processed |
| `query(entity, filters)` | Query another entity programmatically. Core entities (`_elysiandb_core_*`) always return an empty list |
| `count(entity, filters)` | The number of documents `query` would return |
| `sum(entity, filters, field)` | The sum of the numeric values of `field` (a dotted path is allowed) over the documents `query` would return; other values are ignored |
| `group(entity, filters, field[, sumField])` | An object with one key per value of `field` (strings, numbers and booleans) over the documents `query` would return, each holding `count` and, with `sumField`, `sum` |

`count`, `sum` and `group` are optional: they are computed by ElysianDB on the same documents as `query`, with the same ACL rules, without converting them for the script. For example, the spending of a month over all purchases:

```javascript
function postRead(ctx) {
  var months = ctx.group("purchase", { status: { neq: "cancelled" } }, "budget_month", "price")
  var month = months[ctx.entity.id] || { count: 0, sum: 0 }
  ctx.entity.spent = month.sum
  ctx.entity.purchase_count = month.count
}
```

The groups of a result are computed once and reused by every document and every request until the queried entity changes, so a page of 120 months costs one pass over the purchases instead of 120.

---

### Example: Virtual Filtering with `pre_read`

```javascript
function preRead(ctx) {
  ctx.entity.isLate = ctx.entity.dueDate < new Date().toISOString()
  return ctx.entity
}
```

```http
GET /api/task?filter[isLate][eq]=true
```

The filter is ignored during the initial query and applied after the `pre_read` hook has materialized the virtual field.

---

### Example: Enrichment with `post_read`

```javascript
function postRead(ctx) {
  const orders = ctx.query("order", {
    userId: { eq: ctx.entity.id }
  })

  ctx.entity.ordersCount = orders.length
  return ctx.entity
}
```

If `bypass_acl` is disabled, results returned by `query` are filtered using ACL rules.

---

### Hooks at Scale

Hooks behave exactly as described above; ElysianDB only avoids repeating work:

* **Aggregation loops without reading documents.** When a script reads a `ctx.query` result only through a counting or summing loop (`for (var i = 0; i < rows.length; i++) { … total += p.price … count++ … }`), ElysianDB keeps a view of the fields this loop reads, follows every write to it, in the background and from the changed documents only, even during a mass insert and before any read, and computes the loop natively on this view. A filter on `{ field: { eq: <value of the document> } }` shares one view between all its values, so each value only looks at its own documents. For a view of many documents, the result is kept per value of the variables of the loop: a write that does not contribute to it leaves it untouched, a new last document continues it, and any other write computes it again. Results are strictly those of the script, down to the rounding of the sums, in the same document order. The script itself still runs for everything before and after the loop; any case outside this exact shape (`let`, `forEach`, a nested value, a string in a sum, a filter with a wildcard or a date, an ACL limited to its owner, …) runs the original loop in JavaScript, as before.
* **Shared query results.** The result of a `ctx.query` is kept, without converting the documents, as long as it cannot have changed: every document of a page and every following request reads the same result, and a script receives it as a regular array whose objects read their fields on demand. A filter on `{ field: { eq: … } }` only depends on the documents that have or had this value: writes to other documents do not touch it. Any other write to the queried entity updates the kept result from the documents it changed, instead of reading the entity again. A result is never served older than the last acknowledged write. A filter through a reference (`author.name`) depends on other entities and is not kept. With an explicit budget, a result that cannot fit in its share is refused with `503` `server busy`; without one, it is served and simply not kept when it is larger than 256 MB.
* **Reused hook results.** A hook run that reads neither the current time (`Date.now()`, `new Date()` without arguments) nor `Math.random()`, and that does not fail, depends only on the document it receives and on the results of its `ctx.query` calls. Its changes to the document are kept and applied again, without running the script, to the same document as long as the results it queried are unchanged.
* **Indexes prepared in advance.** The fields that the `ctx.query` calls of a script filter on are indexed in the background when the hook is created or changed, and these indexes are kept while the hook exists (see Storage engine internals).
* **Lane.** A hook whose script runs take more than a few milliseconds on average, waits for shared results aside, waits for a slot of the hook lane (see Overload and timeouts).

Each script is compiled once. Every run gets a fresh JavaScript runtime, as before: creating one costs less than a microsecond, and nothing a script leaves in its globals can reach another run. The monitoring gives, per hook, its executions, duration, `ctx.query` calls, rows read and reused results.

#### Cost of an Aggregate per Document

An aggregation loop that keeps only the rows of the current document (the purchases of a month, the steps of a program) visits only those rows when the match is an equality on a value of the document. The equality can be in the `ctx.query` filter, or be a condition at the top of the loop, `if (p.field !== value) { continue }` (or `value !== p.field`), where `value` is set before the loop:

```javascript
function postRead(ctx) {
  var month = ctx.entity.id
  var purchases = ctx.query("purchase", { status: { neq: "cancelled" } })
  var total = 0
  for (var i = 0; i < purchases.length; i++) {
    var p = purchases[i]
    if (p.budget_month !== month) { continue }
    total += p.price || 0
  }
  ctx.entity.spent = total
}
```

Inside the loop, the comparison stays the strict one of JavaScript: case and type count, and `null`, a missing field, each number and each boolean get rows of their own. Rows that do not reach such a condition, for example the purchases paid in instalments that the loop matches on a range of months, are grouped by the values of the fields the loop tests: each group is checked once per value of the document, the outcome is kept across writes, and a document only goes through the rows of the groups that apply to it, computing for each row only the values the loop adds. The result is unchanged: the rows are read in the same order, into the same sums, and a script error on a row is raised for the documents that reach it.

The remaining cost is paid when the aggregate is computed cold: the first time, and again after each write that changes its kept result. Until then, the kept result is reused. A loop that reads its own result inside the loop, and the rows tested on too many different values (more than 4,096 groups), still go through every row for each document: for a page of N documents over M rows, a cold read goes through N × M rows. The groups of rows and the kept outcomes count in the share of hook results in the memory budget; when a view grouped this way does not fit, ElysianDB uses a single view for that loop instead, then the loop in JavaScript, with the same results.

The fast forms:

* **An equality in the filter or at the top of the loop**, when each row belongs to one document only: `ctx.query("purchase", { budget_month: { eq: month }, status: { neq: "cancelled" } })`, then the same loop without the condition, or the loop above. Each document only visits its own rows.
* **`ctx.group`**, when the aggregate is a count or a sum per value of a field (see Hook Context): one pass serves every document.
* **One row per document for rows that apply to several documents.** A purchase paid in instalments counts in several months, but its `budget_month` holds only the first one. An equality on `budget_month` in the filter, like `ctx.group`, would count it in that month only and drop it from the others. Either keep the conditions inside the loop, as above, or store one row per month it applies to, for example a `spending` entity with one document per instalment, each with its own `budget_month` and `amount`, and query that entity with an equality:

```javascript
function postRead(ctx) {
  var month = ctx.entity.id
  var lines = ctx.query("spending", { budget_month: { eq: month } })
  var total = 0, count = 0
  for (var i = 0; i < lines.length; i++) {
    var l = lines[i]
    total += l.amount || 0
    count++
  }
  ctx.entity.spent = total
  ctx.entity.spending_count = count
}
```

Unlike `!==` inside the loop, an equality in the filter follows the `eq` filter: on strings, it ignores case, treats `*` as a wildcard and compares dates as dates. A value with a wildcard or a date keeps the loop in JavaScript, as described above.

---

### Priority and Ordering

Each hook defines a numeric `priority`.
Hooks with higher priority values are executed first.

This allows predictable composition of multiple hooks on the same entity and event.

---

### Behavior on Lists

When listing entities (`GET /api/<entity>`) or querying them (`POST /api/query`):

* Without filter, `offset` and `limit` are applied first, and `pre_read` hooks only run on the documents of the page
* With a filter, documents are first filtered on their stored fields (a condition on a field that the stored document does not have is considered satisfied, since a hook may add it)
* `pre_read` hooks are executed on the remaining documents, in order, and the filters are re-applied, including those targeting virtual fields; once enough documents match to fill the requested page, the remaining ones are skipped
* `offset` and `limit` are applied to the filtered result, so a page always contains the matching documents
* `post_read` hooks are executed for each remaining item

---

### Caching Interaction

When hooks are enabled for an entity:

* REST API caching is automatically bypassed for that entity
* Responses are always computed dynamically

This guarantees hook correctness at the cost of caching for affected entities only.

---

### API Endpoints (Admin Only)

All hook management endpoints require **admin privileges**:

* In `user` mode, requests must include the session cookie or the session token of an admin user (obtained via `POST /api/security/login`)
* In `token` mode, requests must include the instance token (`Authorization: Bearer <token>`)
* In `basic` mode, requests must include valid Basic credentials
* With authentication disabled, the endpoints are open like every other route

| Method | Endpoint                  | Description              |
| ------ | ------------------------- | ------------------------ |
| GET    | `/api/hook/{entity}`      | List hooks for an entity |
| GET    | `/api/hook/id/{id}`       | Retrieve a hook by ID    |
| POST   | `/api/hook/{entity}`      | Create a new hook        |
| PUT    | `/api/hook/id/{id}`       | Update an existing hook  |
| DELETE | `/api/hook/{entity}/{id}` | Delete a hook            |

`PUT /api/hook/id/{id}` is a partial update: fields absent from the body keep their stored value, so `{"enabled": false}` only disables the hook. An empty `script` is replaced with the default script of the event. The response is the full updated hook.

* `404 {"error":"hook not found"}` if the hook does not exist
* `400` if the update leaves `name`, `entity`, `event`, `language` or `script` empty

---

### Example: Creating a Hook

```bash
curl -X POST http://localhost:8089/api/hook/book \
  -H 'Content-Type: application/json' \
  -d '{
    "name": "filterLateBooks",
    "event": "pre_read",
    "language": "javascript",
    "priority": 10,
    "enabled": true,
    "bypass_acl": true,
    "script": "function preRead(ctx) { ctx.entity.isLate = ctx.entity.year < 2000 }"
  }'
```

---

### Use Cases

Typical use cases for hooks include:

* Computing derived or aggregated fields
* Filtering on virtual or computed properties
* Enriching responses with related data
* Implementing read-time projections
* Applying business rules without mutating stored data

Hooks provide a powerful and controlled extension point while keeping the core datastore immutable and predictable.


---

## Transactions

ElysianDB provides a lightweight transaction system allowing clients to queue multiple write, update, and delete operations into an isolated context before applying them atomically.

### Transaction Lifecycle

A transaction follows this sequence:

1. Begin a new transaction.
2. Add operations to the transaction.
3. Commit the transaction to apply all operations.
4. Optionally roll back to discard all pending operations.

### Endpoints

#### Begin a Transaction

```
POST /api/tx/begin
```

Returns a transaction identifier used for subsequent operations.

A transaction can only be used by the user who opened it: for any other user, its id is unknown. The id is an opaque string.

#### Add Operations

Write:

```
POST /api/tx/{txId}/entity/{entity}
```

Body contains the JSON object to create.

Update:

```
PUT /api/tx/{txId}/entity/{entity}/{id}
```

Body contains the fields to update.

The document must already be stored when the update is queued. Otherwise the request is answered `400` with `{"error":"entity not found"}`, even if an earlier operation of the same transaction creates the document: put all of its fields in the write.

Delete:

```
DELETE /api/tx/{txId}/entity/{entity}/{id}
```

Each operation is stored in memory and not applied until commit.

An operation is part of the transaction only when its request is answered `200`. An operation answered with an error, such as `400` or `403`, is not queued and the transaction stays open: a commit applies the queued operations without it. To apply either every operation or none, roll back as soon as one is refused.

#### Commit

```
POST /api/tx/{txId}/commit
```

Checks all queued operations, then executes them in order. If any write validation fails or an update targets a non-existing document, the commit aborts, returns `400` with `{"error":"validation error"}` or `{"error":"update failed"}`, and no operation is applied.

A commit can also be answered with one of the errors listed under Write errors. Its operations are written together: none is applied or, in the case described there, all of them are. Read the data back before running the transaction again.

#### Rollback

```
POST /api/tx/{txId}/rollback
```

Discards all pending operations.

### Isolation and Behavior

Transactions are isolated from the live datastore until committed. Operations accumulated inside a transaction do not affect the current state and cannot be observed by other requests.

Before writing anything, a commit checks the whole sequence of operations against the current data:

* each update must target a document that exists at that point of the sequence (an update after a delete of the same document fails)
* each write must pass schema validation, taking into account the schema changes made by the earlier operations of the transaction

If any check fails, the transaction is aborted, and no changes are applied. Otherwise the operations are applied sequentially:

* Write operations call the standard entity creation logic, including schema validation and sub-entity processing.
* Update operations apply partial updates to the existing document.
* Delete operations remove the targeted entity.

Commits run one at a time. Requests outside transactions are not blocked during a commit.

### Error Handling

* Unknown transaction identifiers return an error for commit or when retrieving the transaction.
* An operation refused when it is added is not part of the transaction (see Add Operations).
* Write validation errors found at commit cause the commit to fail, without applying any operation.
* An update is refused when its document is not stored. If the document is deleted after the update was queued, by another request or by the transaction itself, the commit fails without applying any operation.
* Rollback on unknown transactions succeeds without effect.

### Use Cases

* Batch creation of multiple entities.
* Complex multi-step updates requiring atomicity.
* Staging modifications before applying them.

This system provides atomic grouped modifications while keeping the overall design simple and lightweight.

---

## KV HTTP API

The KV API is a minimal interface for basic key–value operations.

| Method   | Path                      | Description                         |
| -------- | ------------------------- | ----------------------------------- |
| `PUT`    | `/kv/{key}?ttl=seconds`   | Store a value (optional TTL)        |
| `GET`    | `/kv/{key}`               | Retrieve a value                    |
| `GET`    | `/kv/mget?keys=key1,key2` | Retrieve multiple keys              |
| `DELETE` | `/kv/{key}`               | Delete key(s)                       |
| `POST`   | `/save`                   | Force flush to disk                 |
| `POST`   | `/reset`                  | Delete every KV key (REST API documents and their indexes are kept) |
| `GET`    | `/stats`                  | Return runtime metrics (if enabled) |
| `GET`    | `/config`                 | Return the configuration, with secrets redacted |
| `GET`    | `/health`                 | Liveness check, no credentials needed |
| `GET`    | `/ready`                  | Readiness check, no credentials needed |

`PUT` stores the key exactly as it is written in the URL, while `GET` and `DELETE` decode percent-encoded characters first. Use keys that need no encoding: `user:1` works with all three, but a value stored with `PUT /kv/user%3A1` is not found by `GET /kv/user%3A1`.

### Example

```bash
# Store a value
curl -X PUT http://localhost:8089/kv/foo -d 'bar'

# Retrieve it
curl http://localhost:8089/kv/foo

# Store with TTL=10 seconds
curl -X PUT "http://localhost:8089/kv/foo?ttl=10" -d 'bar'
```

A `PUT` without `ttl` (or with `ttl=0`) on a key that has not expired yet replaces the value and keeps the expiration date; once the key has expired, it is stored as a new key without expiration.

---

## TCP Protocol (Redis‑style)

**The TCP protocol is deprecated and disabled: ElysianDB 0.5.0 does not open the TCP port, even with `server.tcp.enabled: true`, and logs a `WARN` at startup. Use the KV HTTP API instead. The rest of this section applies to 0.4.0 and earlier.**

A lightweight text protocol for direct, low‑latency access.

**Commands:**

```
AUTH <credentials>  → OK or ERR invalid credentials
PING                → PONG
SET <key> <value>   → OK
SET TTL=10 <key> <value> → OK (with expiration)
GET <key>           → value
MGET key1 key2 ...  → multiple values
DEL <key>           → Deleted 1
RESET               → OK (deletes every KV key, REST API documents are kept)
SAVE                → OK (flush to disk)
EXIT                → Goodbye! (closes the connection)
```

`SET` without `TTL=` (or with `TTL=0`) on a key that has not expired yet keeps its expiration date; once the key has expired, it is stored as a new key without expiration.

A command line is at most `server.tcp.maxLineKB` long, 128 KB by default, newline included. A longer line closes the connection, and is logged at `warn` as `connection error` with `err="line longer than 131072 bytes"`, the number being the limit in bytes.

### Authentication

When `security.authentication.enabled` is true, every command except `PING`, `EXIT` and `AUTH` answers `ERR auth required` until the connection authenticates with `AUTH`. Authentication lasts for the connection.

| Mode    | Command                       | Accepted credentials                 |
| ------- | ----------------------------- | ------------------------------------ |
| `token` | `AUTH <token>`                | The instance token                   |
| `basic` | `AUTH <username> <password>`  | Any user                             |
| `user`  | `AUTH <username> <password>`  | Admin users only, like `/kv` over HTTP |

The password is everything after the first space, so it may contain spaces. With authentication disabled, `AUTH` answers `OK` and is not needed.

In `basic` and `user` mode, `AUTH` checks a bcrypt hash, which takes tens of milliseconds by design. Authenticate once per connection and keep the connection: to measure the latency of `PING` or of any command, use a connection that is already authenticated. The duration of `AUTH` is shown in monitoring (`tcp_auth_p95_ms`).

A connection that has not authenticated is closed when it sends no complete line for 30 seconds. Failed `AUTH` commands count as failed logins (see Failed logins), and the default admin password is only accepted from the loopback address.

The KV store also holds the REST API indexes and the list of entity types, under keys that start with `api:entity:`. `RESET` and `POST /reset` keep them. A `DEL` or `SET` on one of them breaks the REST API until the next start: at startup, ElysianDB rebuilds the list of entity types and the id indexes from the documents, and logs `rest api indexes repaired` when it had to. Keep the TCP port private (bind it to `127.0.0.1` or disable `server.tcp`) unless clients need it.

### Example (telnet)

```bash
telnet localhost 8088
AUTH my-secret-token
SET foo bar
GET foo
PING
```

The TCP benchmark accepts the same credentials: `cargo run --release --locked --bin elysian_bench -- -addr 127.0.0.1:8088 -auth my-secret-token`.

---

## Indexing

ElysianDB creates indexes by itself: a field gets an index the first time it is sorted or filtered on. The index is built in the background while requests keep working without it, then kept up to date by every write. A restart reopens the indexes saved by the last checkpoint instead of building them again. Indexes have no configuration and are not managed by hand: see **Indexes** in Storage engine internals for their forms, and the index advisor that adapts them.

---

## Persistence & Crash Recovery

Data is automatically persisted:

1. **Periodically**, based on `store.flushIntervalSeconds`
2. **On shutdown** (SIGTERM / SIGINT)
3. **On demand** via HTTP `/save` or TCP `SAVE`

Crash recovery ensures data durability even if the process crashes mid-write. When the recovery log is replayed at startup, KV keys with a TTL keep their expiration date, and keys that expired in the meantime are skipped. Entries of any size are replayed. If a recovery log cannot be read, it is kept next to the data files with a `.failed` suffix (for example `elysiandb.store.recovery.log.failed`) instead of being deleted, and the error is logged.

---

## Runtime Statistics

When `stats.enabled: true`, the following metrics are available at `/stats`:

| Metric                  | Description                     |
| ----------------------- | ------------------------------- |
| `keys_count`            | Number of active keys           |
| `expiration_keys_count` | Keys with TTL                   |
| `uptime_seconds`        | Time since start                |
| `total_requests`        | Total requests handled          |
| `hits` / `misses`       | Successful vs failed lookups    |
| `entities_count`        | Counts all entites in JsonStore |
| `version`               | Version of the running binary   |

The counters are JSON **strings** containing integers (`"1203"`, not `1203`): parse them as numbers on the client side.

Example output:

```json
{
  "keys_count": "1203",
  "expiration_keys_count": "87",
  "uptime_seconds": "3605",
  "total_requests": "184467",
  "hits": "160002",
  "misses": "24465",
  "version": "0.1.14",
  "entities_count": "11062"
}
```

---

## Development

ElysianDB is built with Cargo. Install Rust with [rustup](https://rustup.rs): `rust-toolchain.toml` pins the version, which rustup installs on the first build. The Admin UI needs Node.js 20.19 or later.

```bash
make build-admin   # optional: builds the Admin UI, embedded by the next build
make build && ./elysiandb server
# or
make server
```

The binary embeds the Admin UI found in `adminui/dist` when it is built, or in the folder named by `ELYSIANDB_ADMINUI_DIST`. Without a built UI it still builds, and `/admin` answers `404`.

### Versioning

The version returned on authenticated requests in the `X-Elysian-Version` header, and by `/stats`, is set at build time. `make build`, `make install` and `make server` use `git describe --tags --always --dirty` without its leading `v` (for example `0.1.14` on a release tag, `0.1.14-3-g244e812` three commits later), and `dev` outside a git checkout, from a source archive for example. A plain `cargo build` reports `dev`. To set it yourself, with or without the leading `v`:

```bash
ELYSIANDB_VERSION=0.4.0 cargo build --release
```

Run tests:

```bash
make test
```

Run the TCP benchmark, against ElysianDB 0.4.0 or earlier only:

```bash
make tcp_benchmark
```

### Benchmarks

`elysian_k6.js` benchmarks the HTTP API, key-value routes included (`/kv`), with [k6](https://k6.io). It does not cover the TCP protocol. Requests are sent at a fixed arrival rate (`constant-arrival-rate`), whatever the latency of the server, so a slow server does not slow the load down: requests k6 could not send in time are counted in `dropped_iterations`.

Run it against a server of its own, on a data folder used for nothing else: it empties and refills the entities `bench_docs` and `bench_docs_writes` and the keys `bench-kv-*`.

A run has two phases:

1. **Seed** (`make http_benchmark_seed`): empties the two entities, loads `DOCS` documents of about `DOC_BYTES` bytes into `bench_docs` with the ids `doc-00000000` onwards, sets `KV_KEYS` keys of `KV_BYTES` bytes, then calls `POST /save`. Every document and value is derived from `SEED` and its number alone, so the same parameters always load the same data.
2. **Run** (`make http_benchmark_run`): checks that `bench_docs` holds `DOCS` documents, empties `bench_docs_writes`, sends the list query of the benchmark until its indexes exist (the filter on `category`, the sort on `score`, and from 4,096 documents the composite index of both), waits until `GET /monitoring/details` shows them `ready`, calls `POST /save`, then runs the scenarios one after the other.

`make http_benchmark` runs both. A second run on the same data needs only the run phase: writes go to `bench_docs_writes`, which the run phase empties, and the other writes rewrite documents and keys with their seeded content.

| Scenario | Requests |
| -------- | -------- |
| `read_by_id` | `GET /api/bench_docs/<id>` |
| `write_1kb` | `POST /api/bench_docs_writes` with one new document of `DOC_BYTES` bytes |
| `mix_95_5` | `GET /api/bench_docs/<id>`, and for `MIX_WRITE_PERCENT` % of the requests (5 by default) `PUT /api/bench_docs/<id>` with the seeded document |
| `list_filter_sort` | `GET /api/bench_docs?filter[category][eq]=<category>&sort[score]=desc&limit=20&offset=<0 to 80>` |
| `kv_get_set` | `GET /kv/<key>`, and for `KV_SET_PERCENT` % of the requests (50 by default) `PUT /kv/<key>` with the seeded value |

Ids, categories, pages and keys are drawn from `SEED` and the number of the request. Each scenario runs a warm-up of `WARMUP` seconds, then a measured window of `DURATION` seconds, with `PAUSE` seconds between windows. Only the measured windows are reported. With the defaults, the run phase lasts about 8 minutes, plus the wait for the indexes; the seed phase depends on `DOCS` and on the machine.

Parameters are environment variables, or `make` variables:

| Variable | Default | Meaning |
| -------- | ------- | ------- |
| `BASE_URL` | `http://127.0.0.1:8089` | Address of the server |
| `AUTH_TOKEN` | | Token, for `token` authentication |
| `AUTH_BASIC` | | `user:password` of an admin account, for `basic` authentication. `user` mode is not supported |
| `SEED` | `42` | Seed of the data and of the requests |
| `DOCS` | `1000000` | Documents of `bench_docs` |
| `DOC_BYTES` | `1024` | Size of a document in JSON |
| `CATEGORIES` | `1000` | Distinct values of `category` |
| `KV_KEYS` | `100000` | Keys set by the seed phase |
| `KV_BYTES` | `1024` | Size of a value |
| `SCENARIOS` | all | Comma-separated scenarios to run |
| `RATE` | | Requests per second of every scenario |
| `RATE_READ`, `RATE_WRITE`, `RATE_MIX`, `RATE_LIST`, `RATE_KV` | `5000`, `1000`, `4000`, `1000`, `5000` | Requests per second of one scenario, over `RATE` |
| `STEPS`, `STEPS_<SCENARIO>` | | Comma-separated rates, for example `STEPS_LIST_FILTER_SORT=250,500,1000`: the scenario runs a warm-up and a measured window at each rate, and each rate is reported on its own. Every step adds `WARMUP + DURATION + 2 × PAUSE` seconds |
| `WARMUP` | `30` | Seconds of warm-up before each measured window, `0` for none |
| `DURATION` | `60` | Seconds of each measured window |
| `PAUSE` | `5` | Seconds between windows, during which the requests still running finish |
| `PRE_VUS`, `MAX_VUS` | `50`, `1000` | Virtual users k6 starts with, and may grow to, to keep the rate |
| `LIST_LIMIT`, `LIST_PAGES` | `20`, `5` | Page size and number of pages of the list scenario |
| `MIX_WRITE_PERCENT`, `KV_SET_PERCENT` | `5`, `50` | Share of writes of `mix_95_5` and of sets of `kv_get_set` |
| `INDEX_TIMEOUT` | `600` | Seconds to wait for the indexes before the run stops |
| `SEED_BATCH`, `SEED_PARALLEL` | `500`, `8` | Documents per request and requests at a time during the seed phase |
| `DURABILITY`, `CACHE`, `CONFIG_LABEL` | `unknown`, `unknown`, empty | Labels of the server settings in use, copied into the results. The script does not change the server: set `store.durability`, `store.crashRecovery.enabled` and `api.cache.enabled` in its configuration, and name them here |
| `OUT` | `bench-result.json` | File of the results |

`DOCS` and `SEED` must be the same in both phases. To reproduce a run, start a server on an empty data folder with the configuration to measure, then:

```bash
make http_benchmark BASE_URL=http://127.0.0.1:8089 AUTH_TOKEN=my-secret-token DURABILITY=fsync CACHE=off OUT=fsync-nocache.json
```

To measure another configuration on the same data, restart the server with it on the same folder and run only the run phase:

```bash
make http_benchmark_run BASE_URL=http://127.0.0.1:8089 AUTH_TOKEN=my-secret-token DURABILITY=write CACHE=on OUT=write-cache.json
```

The results file (`format`: `elysiandb-k6-bench/1`) holds the parameters, the labels, the server version and the indexes found before the measure, then one entry per measured window in `scenarios`:

| Field | Meaning |
| ----- | ------- |
| `scenario`, `target_rps`, `measured_seconds` | The scenario, its rate and the length of its window |
| `requests`, `throughput_rps` | Answers received in the window, and that number divided by its length |
| `p50_ms`, `p95_ms`, `p99_ms`, `max_ms`, `avg_ms` | Latency of these answers, in milliseconds |
| `error_rate` | Share of answers with an error status, from `0` to `1` |
| `dropped_iterations` | Requests k6 could not send in time. Above `0`, the window did not hold its rate: raise `MAX_VUS`, or lower the rate |
| `ops` | For `mix_95_5` (`read`, `write`) and `kv_get_set` (`get`, `set`), the same counts and latencies per kind of request |

k6 also prints these numbers as a table at the end of the run. Run k6 on the same machine as the server only when that is the setup to measure: both then share the CPUs.

---

## Command-Line Interface (CLI)

ElysianDB provides a command-line interface with nine commands. `elysiandb help` lists them. Options of the binary, such as `--config`, go before the command: `elysiandb --config elysian.yaml backup`.

### 1. `server` (default)

Starts the ElysianDB server using the configuration file.

```bash
elysiandb server
```

Running the binary without arguments is equivalent:

```bash
elysiandb
```

---

### 2. `create-user` (basic or user authentication only)

Creates a new user.

```bash
elysiandb create-user
```

The command interactively prompts for:

* username
* role (`admin` or `user`)
* password

The user is stored in a core entity. The same rules as `POST /api/security/user` apply: the password has at least 8 characters, and an existing username is refused.

---

### 3. `delete-user` (basic or user authentication only)

Deletes an existing user.

```bash
elysiandb delete-user
```

The command prompts for the username to remove. The default `admin` user and the last admin user cannot be deleted. If the user does not exist, the command says so. A user and their access rights are always removed together. After a disk write error, check whether the user still exists: the deletion can still be saved once the disk accepts writes again.

---

### 4. `change-password` (basic or user authentication only)

Changes the password of an existing user.

```bash
elysiandb change-password
```

The command prompts for the username and the new password, which must have at least 8 characters. If the user does not exist, an error is returned. The open sessions of the user end.

---

### 5. `backup`

Writes a full backup archive (see Backup and Restore).

```bash
elysiandb backup --output /backups
```

The archive is written to `<folder>/elysiandb-backup-<UTC date>.tar.gz`, in the current folder without `--output`. Run it while ElysianDB is stopped, or use `GET /api/backup` on a running instance. The archive holds `users.key` and the password hashes: store it like the data folder. `--skip-unreadable` leaves out the documents that cannot be read (see Documents that cannot be read). The exit code is `0` after a complete archive, `1` when none is written and `3` after an incomplete one.

---

### 6. `restore`

Replaces all the data with a backup archive (see Backup and Restore).

```bash
elysiandb restore /backups/elysiandb-backup-20261101T091400Z.tar.gz
```

The archive is checked first; an invalid archive is refused and the data is left as it was. The command then asks for a typed `yes`. `--force` skips the question, for scripts:

```bash
elysiandb restore /backups/elysiandb-backup-20261101T091400Z.tar.gz --force
```

Run it while ElysianDB is stopped. After an interrupted restore, it is the only command that opens the storage and still runs.

---

### 7. `reset`

Deletes the data folder, schemas and users included.

```bash
elysiandb reset --force
```

The command asks for a typed `yes`, then exits without deleting anything unless `--force` is passed. Run it while ElysianDB is stopped.

---

### 8. `export-legacy`

Writes the data as a 0.2.4 data folder, to go back to 0.2.4 with the writes made since the upgrade (see Upgrading from 0.2.4).

```bash
elysiandb export-legacy --output /tmp/elysiandb-0.2.4
```

The folder must be empty or not exist. It receives `elysiandb.json`, `elysiandbjson.json`, `elysiandb.expiration.json`, `users.key` and `sessions.json`. Run it while ElysianDB is stopped.

A 0.2.4 data folder cannot hold a KV key that is not valid UTF-8: its invalid bytes are replaced, and the command gives the number of such keys. When two keys would get the same name, nothing is exported and the command gives the number of such pairs. `elysiandb backup --show-keys` prints the names of these keys, see [KV keys that block a backup](#kv-keys-that-block-a-backup). Two documents that would get the same name stop the export too, and the error names both. A document stored as `null` is left out, with a `WARN`.

---

### 9. `help`

Lists the available commands.

```bash
elysiandb help
```

---

## Requirements

`create-user`, `delete-user` and `change-password` require authentication in `basic` or `user` mode:

```yaml
security:
  authentication:
    enabled: true
    mode: basic # or user
```

These commands are not available when using the `token` authentication mode. They exit with code `1` when they fail.

---

## Docker

```bash
docker run --rm -p 127.0.0.1:8089:8089 taymour/elysiandb:latest
```

The default configuration disables authentication, so these commands publish the port on `127.0.0.1` only. Enable authentication before you open it to a network.

With persistence:

```bash
docker run -d --name elysiandb \
  -p 127.0.0.1:8089:8089 \
  -v elysian-data:/data \
  taymour/elysiandb:latest
```

The image uses `docker/elysian.yaml`, with authentication and the Admin UI disabled. Its `server.http.allowedHosts` is `[]`: it answers requests for an IP address, a name without a dot or a local name. Another name, such as a real domain name or `name.namespace`, must be listed (see Allowed hosts). Mount your own configuration to change it:

```bash
docker run -d --name elysiandb \
  -p 127.0.0.1:8089:8089 \
  -v elysian-data:/data \
  -v $(pwd)/elysian.yaml:/app/elysian.yaml:ro \
  taymour/elysiandb:latest
```

* The image contains the Admin UI: set `adminui.enabled: true` and `security.authentication.mode: user` to serve it at `/admin`.
* Inside a container, clients connect through the Docker network, not the loopback address, so the default `admin` password is refused (see Default admin password). Set `ELYSIANDB_ADMIN_PASSWORD` the first time the container starts on an empty volume: `docker run -e ELYSIANDB_ADMIN_PASSWORD='a-long-password' ...`. For an existing volume, stop and remove the container, run `docker run --rm -it -v elysian-data:/data -v "$(pwd)/elysian.yaml:/app/elysian.yaml:ro" taymour/elysiandb:latest change-password`, then start the server again.
* The `HEALTHCHECK` calls `/health`, which works in every authentication mode.
* Images report the version computed by `git describe` at build time. To build one yourself: `docker build --build-arg VERSION=$(git describe --tags --always) -t elysiandb .`. Without `VERSION`, from a source archive for example, the image reports `dev`.
* The build compiles a static binary for the platform of the machine that runs it: on an amd64 machine, `docker build --platform linux/amd64 --build-arg VERSION=$(git describe --tags --always) -t elysiandb .` needs neither cross-compilation nor emulation. For another platform, `--platform linux/arm64` on an amd64 machine or the reverse, the binary is cross-compiled with `cargo-zigbuild` and only the few commands of the final Alpine stage run under emulation. The build needs BuildKit, the default builder of Docker since version 23.
* On a machine with 4 cores, a first build takes about 5 minutes, depending on the network: one to two minutes compile ElysianDB, the rest downloads the base images and the crates, builds the Admin UI and installs the musl tools. Later builds reuse the downloaded crates and the compiled dependencies.
