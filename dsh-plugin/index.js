/**
 * BiVox ⇄ DeepSeek Harness composer bridge — host half (D-031).
 *
 * Runs inside the DSH host process, on the SAME machine as bivox-core.
 * It reads the ASR bus socket ($XDG_RUNTIME_DIR/bivox/bus.sock — the same
 * NDJSON fan-out protocol bivox-capture speaks) and re-serves it to the
 * browser as Server-Sent Events on the DSH web origin; a POST endpoint
 * starts/stops a CLAIMED session through core.sock (claim=true tells
 * bivox-core to suppress the capture window —
 * the browser half inserts the final text into the composer draft itself
 * through the host's own inputActions API).
 *
 * Routes:
 *   GET  <prefix>/ping     JSON diagnostics (sockets, reachability, uid)
 *   GET  <prefix>/stream   SSE: every bus NDJSON message as a `data:` line
 *   POST <prefix>/session  {"op":"start"|"stop"|"cancel","mode":"auto"|"hold"}
 *
 * Row config (all optional):
 *   route_prefix   default "/bivox"
 *   runtime_dir    default $XDG_RUNTIME_DIR (else /tmp) — bivox socket dir
 *   bus_sock / core_sock   explicit socket paths, override the derived ones
 */
import { createConnection } from 'node:net'
import { join } from 'node:path'

export const inject = ['webServer']

function sockPaths(config) {
  const base = (config && config.runtime_dir) || process.env.XDG_RUNTIME_DIR || '/tmp'
  return {
    bus: (config && config.bus_sock) || join(base, 'bivox', 'bus.sock'),
    core: (config && config.core_sock) || join(base, 'bivox', 'core.sock'),
  }
}

/** One NDJSON request to core.sock, one JSON reply (the ctl protocol). */
function ctl(corePath, request, cb) {
  let conn
  try {
    conn = createConnection({ path: corePath })
  } catch (e) {
    return cb({ ok: false, err: String((e && e.code) || e) })
  }
  let settled = false
  const done = (v) => {
    if (settled) return
    settled = true
    clearTimeout(timer)
    try { conn.destroy() } catch {}
    cb(v)
  }
  const timer = setTimeout(() => done({ ok: false, err: 'core-timeout' }), 4000)
  conn.on('error', (e) => done({ ok: false, err: String((e && e.code) || e) }))
  conn.on('connect', () => conn.write(JSON.stringify(request) + '\n'))
  let buf = ''
  conn.on('data', (d) => {
    buf += d.toString('utf8')
    const nl = buf.indexOf('\n')
    if (nl < 0) return
    let parsed
    try {
      parsed = JSON.parse(buf.slice(0, nl))
    } catch {
      parsed = { ok: false, err: 'bad-core-reply' }
    }
    done(parsed)
  })
}

/**
 * SSE relay of the bus. The 200 is written only AFTER the bus connection
 * is real — a failed one answers 503 JSON, so EventSource onerror cannot
 * mistake an open-but-dead stream for a live session.
 */
function streamHandler(busPath, corePath, req, res) {
  if (req.method !== 'GET') {
    res.writeHead(405, { allow: 'GET' })
    return res.end()
  }
  let conn
  try {
    conn = createConnection({ path: busPath })
  } catch (e) {
    res.writeHead(503, { 'content-type': 'application/json' })
    return res.end(JSON.stringify({ ok: false, err: 'bus-unreachable' }))
  }
  let live = false
  const fail = () => {
    if (live) return
    try { conn.destroy() } catch {}
    res.writeHead(503, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ ok: false, err: 'bus-unreachable' }))
  }
  const timer = setTimeout(fail, 2000)
  conn.on('error', fail)
  conn.on('connect', () => {
    if (live || res.headersSent) return
    clearTimeout(timer)
    live = true
    res.writeHead(200, {
      'content-type': 'text/event-stream; charset=utf-8',
      'cache-control': 'no-cache, no-transform',
      'x-accel-buffering': 'no',
    })
    res.write(': bivox-stream\n\n')

    let pending = ''
    let sawSpeech = false // a session with at least one partial was relayed
    let finished = false  // its final was relayed
    const beat = setInterval(() => {
      if (!res.writableEnded) { try { res.write(': p\n\n') } catch {} }
    }, 15000)
    const finish = () => {
      clearInterval(beat)
      try { conn.destroy() } catch {}
      // Browser vanished mid-dictation with the final still unwitnessed:
      // cancel so core releases the claim and the worker flushes cleanly.
      if (sawSpeech && !finished) ctl(corePath, { op: 'cancel' }, () => {})
    }
    conn.on('close', () => { if (!res.writableEnded) { clearInterval(beat); res.end() } })
    conn.on('data', (d) => {
      if (res.writableEnded) return
      pending += d.toString('utf8')
      let nl
      while ((nl = pending.indexOf('\n')) >= 0) {
        const line = pending.slice(0, nl).trim()
        pending = pending.slice(nl + 1)
        if (!line) continue
        try {
          const m = JSON.parse(line)
          if (m && m.t === 'asr.partial') sawSpeech = true
          if (m && m.t === 'asr.final') finished = true
        } catch {}
        res.write(`data: ${line}\n\n`)
      }
    })
    req.on('close', finish)
    req.on('error', finish)
  })
}

/** GET: diagnostics — route presence, socket paths, reachability. */
function pingHandler(busPath, corePath, req, res) {
  if (req.method !== 'GET') {
    res.writeHead(405, { allow: 'GET' })
    return res.end()
  }
  const probe = (path, cb) => {
    let c
    try {
      c = createConnection({ path })
    } catch (e) {
      return cb({ reachable: false, err: String((e && e.code) || e) })
    }
    const t = setTimeout(() => {
      try { c.destroy() } catch {}
      cb({ reachable: false, err: 'timeout' })
    }, 1500)
    c.on('error', (e) => {
      clearTimeout(t)
      cb({ reachable: false, err: String((e && e.code) || e) })
    })
    c.on('connect', () => {
      clearTimeout(t)
      try { c.destroy() } catch {}
      cb({ reachable: true })
    })
  }
  probe(busPath, (bus) => {
    probe(corePath, (core) => {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({
        ok: bus.reachable && core.reachable,
        plugin: '0.2.0',
        host_user: typeof process.getuid === 'function' ? process.getuid() : null,
        xdg_runtime: process.env.XDG_RUNTIME_DIR || null,
        bus: { path: busPath, ...bus },
        core: { path: corePath, ...core },
      }))
    })
  })
}

/** POST a claimed session command to core. */
function sessionHandler(corePath, req, res) {
  if (req.method !== 'POST') {
    res.writeHead(405, { allow: 'POST' })
    return res.end()
  }
  let body = ''
  let overflow = false
  req.on('data', (c) => {
    body += c
    if (body.length > 4096 && !overflow) {
      overflow = true
      res.writeHead(413)
      res.end()
    }
  })
  req.on('end', () => {
    if (overflow) return
    let msg
    try {
      msg = JSON.parse(body || '{}')
    } catch {
      res.writeHead(400, { 'content-type': 'application/json' })
      return res.end('{"ok":false,"err":"bad-json"}')
    }
    const op = msg.op
    if (op !== 'start' && op !== 'stop' && op !== 'cancel') {
      res.writeHead(400, { 'content-type': 'application/json' })
      return res.end('{"ok":false,"err":"bad-op"}')
    }
    const request = { op }
    if (op === 'start') {
      request.claim = true // D-031: the plugin inserts — no capture window
      if (msg.mode === 'auto' || msg.mode === 'hold') request.mode = msg.mode
    }
    ctl(corePath, request, (v) => {
      res.writeHead(v.ok ? 200 : 503, { 'content-type': 'application/json' })
      res.end(JSON.stringify(v))
    })
  })
}

export function apply(ctx, config) {
  const prefix = (config && config.route_prefix) || '/bivox'
  const { bus, core } = sockPaths(config)

  ctx.effect(
    () => ctx.webServer.register({
      kind: 'exact',
      path: prefix + '/stream',
      handler: (req, res) => streamHandler(bus, core, req, res),
    }),
    'bivox: SSE stream route',
  )
  ctx.effect(
    () => ctx.webServer.register({
      kind: 'exact',
      path: prefix + '/ping',
      handler: (req, res) => pingHandler(bus, core, req, res),
    }),
    'bivox: ping route',
  )
  ctx.effect(
    () => ctx.webServer.register({
      kind: 'exact',
      path: prefix + '/session',
      handler: (req, res) => sessionHandler(core, req, res),
    }),
    'bivox: session route',
  )
}
