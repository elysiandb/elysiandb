import http from 'k6/http'
import exec from 'k6/execution'
import encoding from 'k6/encoding'
import { sleep } from 'k6'

const env = (name, fallback) => (__ENV[name] !== undefined && __ENV[name] !== '' ? __ENV[name] : fallback)
const envInt = (name, fallback) => parseInt(env(name, String(fallback)), 10)

const PHASE = env('PHASE', 'run')
const BASE = env('BASE_URL', 'http://127.0.0.1:8089').replace(/\/+$/, '')
const ENTITY = env('ENTITY', 'bench_docs')
const WRITE_ENTITY = env('WRITE_ENTITY', `${ENTITY}_writes`)
const KV_PREFIX = env('KV_PREFIX', 'bench-kv-')
const SEED = envInt('SEED', 42)
const DOCS = envInt('DOCS', 1000000)
const DOC_BYTES = envInt('DOC_BYTES', 1024)
const CATEGORIES = Math.max(1, Math.min(envInt('CATEGORIES', 1000), DOCS))
const KV_KEYS = envInt('KV_KEYS', 100000)
const KV_BYTES = envInt('KV_BYTES', 1024)
const SEED_BATCH = envInt('SEED_BATCH', 500)
const SEED_PARALLEL = envInt('SEED_PARALLEL', 8)
const LIST_LIMIT = envInt('LIST_LIMIT', 20)
const LIST_PAGES = envInt('LIST_PAGES', 5)
const MIX_WRITE_PERCENT = envInt('MIX_WRITE_PERCENT', 5)
const KV_SET_PERCENT = envInt('KV_SET_PERCENT', 50)
const WARMUP = envInt('WARMUP', 30)
const DURATION = envInt('DURATION', 60)
const PAUSE = envInt('PAUSE', 5)
const INDEX_TIMEOUT = envInt('INDEX_TIMEOUT', 600)
const PRE_VUS = envInt('PRE_VUS', 50)
const MAX_VUS = envInt('MAX_VUS', 1000)
const AUTH_TOKEN = env('AUTH_TOKEN', '')
const AUTH_BASIC = env('AUTH_BASIC', '')
const OUT = env('OUT', 'bench-result.json')
const LABEL_DURABILITY = env('DURABILITY', 'unknown')
const LABEL_CACHE = env('CACHE', 'unknown')
const LABEL_CONFIG = env('CONFIG_LABEL', '')

const SCENARIOS = [
  { name: 'read_by_id', exec: 'readById', rate: 'RATE_READ', fallback: 5000 },
  { name: 'write_1kb', exec: 'write1kb', rate: 'RATE_WRITE', fallback: 1000 },
  { name: 'mix_95_5', exec: 'mix', rate: 'RATE_MIX', fallback: 4000 },
  { name: 'list_filter_sort', exec: 'listFilterSort', rate: 'RATE_LIST', fallback: 1000 },
  { name: 'kv_get_set', exec: 'kvGetSet', rate: 'RATE_KV', fallback: 5000 },
]

const selected = env('SCENARIOS', SCENARIOS.map((s) => s.name).join(',')).split(',').map((s) => s.trim()).filter(Boolean)
for (const name of selected) {
  if (!SCENARIOS.find((s) => s.name === name)) {
    throw new Error(`unknown scenario ${name}`)
  }
}

function ratesFor(s) {
  const steps = env(`STEPS_${s.name.toUpperCase()}`, env('STEPS', ''))
  if (steps) {
    return steps.split(',').map((r) => parseInt(r.trim(), 10)).filter((r) => r > 0)
  }
  return [envInt(s.rate, envInt('RATE', s.fallback))]
}

function plan() {
  const out = []
  let t = 0
  for (const s of SCENARIOS) {
    if (!selected.includes(s.name)) {
      continue
    }
    for (const rate of ratesFor(s)) {
      const id = `${s.name}_r${rate}`
      if (WARMUP > 0) {
        out.push({ key: `${id}_warmup`, scenario: s.name, exec: s.exec, rate, start: t, seconds: WARMUP, measured: false })
        t += WARMUP + PAUSE
      }
      out.push({ key: id, scenario: s.name, exec: s.exec, rate, start: t, seconds: DURATION, measured: true })
      t += DURATION + PAUSE
    }
  }
  return out
}

const PLAN = PHASE === 'run' ? plan() : []

function buildOptions() {
  const base = {
    summaryTrendStats: ['avg', 'min', 'med', 'p(95)', 'p(99)', 'max', 'count'],
    discardResponseBodies: true,
    batch: SEED_PARALLEL * 16,
    batchPerHost: SEED_PARALLEL * 16,
    setupTimeout: `${INDEX_TIMEOUT + 600}s`,
    teardownTimeout: '60s',
  }
  if (PHASE === 'seed') {
    return Object.assign(base, {
      setupTimeout: '60s',
      scenarios: { seed: { executor: 'shared-iterations', vus: 1, iterations: 1, maxDuration: '24h', exec: 'seed' } },
    })
  }
  const scenarios = {}
  const thresholds = {}
  for (const p of PLAN) {
    scenarios[p.key] = {
      executor: 'constant-arrival-rate',
      exec: p.exec,
      rate: p.rate,
      timeUnit: '1s',
      duration: `${p.seconds}s`,
      preAllocatedVUs: PRE_VUS,
      maxVUs: MAX_VUS,
      startTime: `${p.start}s`,
      gracefulStop: `${PAUSE}s`,
      tags: { bench: p.key, phase: p.measured ? 'measure' : 'warmup' },
    }
    if (p.measured) {
      thresholds[`http_req_duration{bench:${p.key}}`] = ['max>=0']
      thresholds[`http_reqs{bench:${p.key}}`] = ['count>=0']
      thresholds[`http_req_failed{bench:${p.key}}`] = ['rate>=0']
      thresholds[`dropped_iterations{bench:${p.key}}`] = ['count>=0']
      for (const op of opsOf(p.scenario)) {
        thresholds[`http_req_duration{bench:${p.key},op:${op}}`] = ['max>=0']
        thresholds[`http_reqs{bench:${p.key},op:${op}}`] = ['count>=0']
      }
    }
  }
  return Object.assign(base, { scenarios, thresholds })
}

function opsOf(scenario) {
  if (scenario === 'mix_95_5') {
    return ['read', 'write']
  }
  if (scenario === 'kv_get_set') {
    return ['get', 'set']
  }
  return []
}

export const options = buildOptions()

function headers(extra) {
  const h = Object.assign({}, extra || {})
  if (AUTH_TOKEN) {
    h.Authorization = `Bearer ${AUTH_TOKEN}`
  } else if (AUTH_BASIC) {
    h.Authorization = `Basic ${encoding.b64encode(AUTH_BASIC)}`
  }
  return h
}

const JSON_HEADERS = headers({ 'Content-Type': 'application/json' })
const PLAIN_HEADERS = headers({ 'Content-Type': 'application/octet-stream' })
const GET_HEADERS = headers()

function mix32(x) {
  x = Math.imul(x ^ (x >>> 16), 0x7feb352d)
  x = Math.imul(x ^ (x >>> 15), 0x846ca68b)
  return (x ^ (x >>> 16)) >>> 0
}

function rng(a, b, c) {
  let s = mix32(mix32(mix32(SEED ^ 0x9e3779b9) ^ a) ^ b) ^ (c || 0)
  return function () {
    s = (s + 0x6d2b79f5) | 0
    let t = Math.imul(s ^ (s >>> 15), 1 | s)
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
  }
}

const ALPHABET = 'abcdefghijklmnopqrstuvwxyz0123456789'
const POOL = (() => {
  const r = rng(1, 0)
  let s = ''
  for (let i = 0; i < 65536; i++) {
    s += ALPHABET[Math.floor(r() * ALPHABET.length)]
  }
  return s
})()

function filler(r, n) {
  if (n <= 0) {
    return ''
  }
  let out = ''
  while (out.length < n) {
    const take = Math.min(n - out.length, 4096)
    const at = Math.floor(r() * (POOL.length - take))
    out += POOL.substring(at, at + take)
  }
  return out
}

const pad = (n, w) => String(n).padStart(w, '0')
const docId = (i) => `doc-${pad(i, 8)}`
const category = (i) => `cat-${pad(i, 5)}`

function makeDoc(space, i, id) {
  const r = rng(space, i)
  const doc = {
    id,
    category: category(Math.floor(r() * CATEGORIES)),
    score: Math.floor(r() * 1000000),
    title: `title ${filler(r, 24)}`,
    created: new Date(Date.UTC(2024, 0, 1) + Math.floor(r() * 365 * 86400) * 1000).toISOString(),
    tags: [filler(r, 6), filler(r, 6), filler(r, 6)],
    body: '',
  }
  const room = DOC_BYTES - JSON.stringify(doc).length
  doc.body = filler(r, room)
  return doc
}

const seedDoc = (i) => makeDoc(2, i, docId(i))
const kvKey = (i) => `${KV_PREFIX}${pad(i, 8)}`
const kvValue = (i) => filler(rng(3, i), KV_BYTES)

function pick(space, n, bound) {
  return Math.floor(rng(space, n)() * bound)
}

const TEXT = (h, extra) => Object.assign({ headers: h, responseType: 'text' }, extra || {})

function must(res, ok, what) {
  if (!ok.includes(res.status)) {
    exec.test.abort(`${what}: status ${res.status} ${String(res.body).substring(0, 200)}`)
  }
  return res
}

function count(entity) {
  const res = must(http.get(`${BASE}/api/${entity}/count`, TEXT(GET_HEADERS)), [200], `count ${entity}`)
  return JSON.parse(res.body).count
}

export function seed() {
  const started = Date.now()
  must(http.del(`${BASE}/api/${ENTITY}`, null, { headers: GET_HEADERS }), [200, 204, 404], 'empty entity')
  must(http.del(`${BASE}/api/${WRITE_ENTITY}`, null, { headers: GET_HEADERS }), [200, 204, 404], 'empty write entity')
  let next = 0
  while (next < DOCS) {
    const reqs = []
    for (let p = 0; p < SEED_PARALLEL && next < DOCS; p++) {
      const docs = []
      for (let k = 0; k < SEED_BATCH && next < DOCS; k++, next++) {
        docs.push(seedDoc(next))
      }
      reqs.push({ method: 'POST', url: `${BASE}/api/${ENTITY}`, body: JSON.stringify(docs), params: TEXT(JSON_HEADERS, { timeout: '120s' }) })
    }
    for (const res of http.batch(reqs)) {
      must(res, [200], 'seed documents')
    }
  }
  let k = 0
  while (k < KV_KEYS) {
    const reqs = []
    for (let p = 0; p < SEED_PARALLEL * 16 && k < KV_KEYS; p++, k++) {
      reqs.push({ method: 'PUT', url: `${BASE}/kv/${kvKey(k)}`, body: kvValue(k), params: TEXT(PLAIN_HEADERS) })
    }
    for (const res of http.batch(reqs)) {
      must(res, [204], 'seed kv')
    }
  }
  must(http.post(`${BASE}/save`, null, { headers: GET_HEADERS, timeout: '600s' }), [200, 204], 'save')
  const n = count(ENTITY)
  if (n !== DOCS) {
    exec.test.abort(`seeded ${n} documents, expected ${DOCS}`)
  }
  console.log(`seeded ${DOCS} documents and ${KV_KEYS} keys in ${Math.round((Date.now() - started) / 1000)} s`)
}

function listUrl(n) {
  const r = rng(5, n)
  const cat = category(Math.floor(r() * CATEGORIES))
  const offset = Math.floor(r() * LIST_PAGES) * LIST_LIMIT
  return `${BASE}/api/${ENTITY}?filter[category][eq]=${cat}&sort[score]=desc&limit=${LIST_LIMIT}&offset=${offset}`
}

function indexesReady() {
  const res = must(http.get(`${BASE}/monitoring/details`, TEXT(GET_HEADERS)), [200], 'monitoring details')
  const mine = (JSON.parse(res.body).indexes || []).filter((x) => x.entity === ENTITY)
  const has = (prefix) => mine.some((x) => x.index.startsWith(prefix) && x.state === 'ready')
  const filter = has('f:category') || has('b:category')
  const sort = has('s:score')
  const composite = DOCS < 4096 || has('c:category')
  const building = mine.some((x) => x.state === 'building')
  return { ready: filter && sort && composite && !building, indexes: mine.map((x) => `${x.index}=${x.state}`) }
}

export function setup() {
  if (PHASE !== 'run') {
    return null
  }
  const probe = must(http.get(`${BASE}/api/${ENTITY}/count`, TEXT(GET_HEADERS)), [200], 'count')
  const n = JSON.parse(probe.body).count
  if (n !== DOCS) {
    exec.test.abort(`${ENTITY} holds ${n} documents, expected ${DOCS}: run PHASE=seed first with the same DOCS`)
  }
  must(http.del(`${BASE}/api/${WRITE_ENTITY}`, null, { headers: GET_HEADERS }), [200, 204, 404], 'empty write entity')
  for (let i = 0; i < 16; i++) {
    must(http.get(listUrl(1000000 + i), TEXT(GET_HEADERS)), [200], 'list warm query')
  }
  const deadline = Date.now() + INDEX_TIMEOUT * 1000
  let state = indexesReady()
  while (!state.ready) {
    if (Date.now() > deadline) {
      exec.test.abort(`indexes not ready after ${INDEX_TIMEOUT} s: ${state.indexes.join(', ')}`)
    }
    sleep(1)
    state = indexesReady()
  }
  must(http.post(`${BASE}/save`, null, { headers: GET_HEADERS, timeout: '600s' }), [200, 204], 'save')
  return {
    server_version: probe.headers['X-Elysian-Version'] || null,
    indexes: state.indexes,
    started_at: new Date().toISOString(),
  }
}

const iter = () => exec.scenario.iterationInTest

export function readById() {
  const i = pick(10, iter(), DOCS)
  http.get(`${BASE}/api/${ENTITY}/${docId(i)}`, { headers: GET_HEADERS })
}

export function write1kb() {
  const n = iter()
  const key = exec.scenario.name
  const doc = makeDoc(4, n, `w-${key}-${pad(n, 9)}`)
  http.post(`${BASE}/api/${WRITE_ENTITY}`, JSON.stringify(doc), { headers: JSON_HEADERS })
}

export function mix() {
  const n = iter()
  const i = pick(11, n, DOCS)
  if (pick(12, n, 100) < MIX_WRITE_PERCENT) {
    http.put(`${BASE}/api/${ENTITY}/${docId(i)}`, JSON.stringify(seedDoc(i)), { headers: JSON_HEADERS, tags: { op: 'write' } })
  } else {
    http.get(`${BASE}/api/${ENTITY}/${docId(i)}`, { headers: GET_HEADERS, tags: { op: 'read' } })
  }
}

export function listFilterSort() {
  http.get(listUrl(iter()), { headers: GET_HEADERS })
}

export function kvGetSet() {
  const n = iter()
  const i = pick(13, n, KV_KEYS)
  const url = `${BASE}/kv/${kvKey(i)}`
  if (pick(14, n, 100) < KV_SET_PERCENT) {
    http.put(url, kvValue(i), { headers: PLAIN_HEADERS, tags: { op: 'set' } })
  } else {
    http.get(url, { headers: GET_HEADERS, tags: { op: 'get' } })
  }
}

function value(data, name, stat) {
  const m = data.metrics[name]
  if (!m || !m.values || m.values[stat] === undefined) {
    return null
  }
  return m.values[stat]
}

function latency(data, sel, seconds) {
  const d = `http_req_duration{${sel}}`
  const requests = value(data, `http_reqs{${sel}}`, 'count') || 0
  return {
    requests,
    throughput_rps: Math.round((requests / seconds) * 100) / 100,
    p50_ms: value(data, d, 'med'),
    p95_ms: value(data, d, 'p(95)'),
    p99_ms: value(data, d, 'p(99)'),
    max_ms: value(data, d, 'max'),
    avg_ms: value(data, d, 'avg'),
  }
}

function report(data) {
  const results = []
  for (const p of PLAN.filter((x) => x.measured)) {
    const sel = `bench:${p.key}`
    const entry = Object.assign(
      { scenario: p.scenario, target_rps: p.rate, measured_seconds: p.seconds },
      latency(data, sel, p.seconds),
      {
        error_rate: value(data, `http_req_failed{${sel}}`, 'rate'),
        dropped_iterations: value(data, `dropped_iterations{${sel}}`, 'count') || 0,
      },
    )
    const ops = opsOf(p.scenario)
    if (ops.length) {
      entry.ops = {}
      for (const op of ops) {
        entry.ops[op] = latency(data, `${sel},op:${op}`, p.seconds)
      }
    }
    results.push(entry)
  }
  return {
    format: 'elysiandb-k6-bench/1',
    base_url: BASE,
    labels: { durability: LABEL_DURABILITY, cache: LABEL_CACHE, config: LABEL_CONFIG },
    server: data.setup_data || null,
    parameters: {
      seed: SEED,
      docs: DOCS,
      doc_bytes: DOC_BYTES,
      categories: CATEGORIES,
      kv_keys: KV_KEYS,
      kv_bytes: KV_BYTES,
      list_limit: LIST_LIMIT,
      list_pages: LIST_PAGES,
      mix_write_percent: MIX_WRITE_PERCENT,
      kv_set_percent: KV_SET_PERCENT,
      warmup_seconds: WARMUP,
      measured_seconds: DURATION,
      pause_seconds: PAUSE,
      pre_allocated_vus: PRE_VUS,
      max_vus: MAX_VUS,
      scenarios: selected,
    },
    scenarios: results,
  }
}

function table(r) {
  const f = (v) => (v === null || v === undefined ? '-' : (Math.round(v * 100) / 100).toString())
  const lines = ['scenario                  target     rps      p50      p95      p99      max   err  dropped']
  for (const s of r.scenarios) {
    lines.push(
      [
        s.scenario.padEnd(22),
        String(s.target_rps).padStart(9),
        f(s.throughput_rps).padStart(8),
        f(s.p50_ms).padStart(8),
        f(s.p95_ms).padStart(8),
        f(s.p99_ms).padStart(8),
        f(s.max_ms).padStart(8),
        f(s.error_rate).padStart(5),
        String(s.dropped_iterations).padStart(8),
      ].join(' '),
    )
  }
  return `${lines.join('\n')}\nlatencies in ms, results written to ${OUT}\n`
}

export function handleSummary(data) {
  if (PHASE !== 'run') {
    return { stdout: '' }
  }
  const r = report(data)
  return { [OUT]: JSON.stringify(r, null, 2), stdout: table(r) }
}
