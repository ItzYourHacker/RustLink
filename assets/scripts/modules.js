globalThis.__modules = (() => {
  const host = globalThis.__node
  const later = (run) => setImmediate(run)
  const failure = (error) => {
    const made = new Error(error.message ?? String(error))
    const [, code] = /^([A-Z][A-Z0-9_]+):/.exec(made.message) ?? []
    return code ? Object.assign(made, { code }) : made
  }

  class EventEmitter {
    #listeners = new Map()
    on(name, listener) {
      this.#listeners.set(name, [
        ...(this.#listeners.get(name) ?? []),
        listener,
      ])
      return this
    }
    addListener(name, listener) {
      return this.on(name, listener)
    }
    prependListener(name, listener) {
      this.#listeners.set(name, [
        listener,
        ...(this.#listeners.get(name) ?? []),
      ])
      return this
    }
    once(name, listener) {
      const single = (...values) => {
        this.off(name, single)
        return listener.apply(this, values)
      }
      single.listener = listener
      return this.on(name, single)
    }
    off(name, listener) {
      const kept = (this.#listeners.get(name) ?? []).filter(
        (known) => known !== listener && known.listener !== listener,
      )
      if (kept.length > 0) this.#listeners.set(name, kept)
      else this.#listeners.delete(name)
      return this
    }
    removeListener(name, listener) {
      return this.off(name, listener)
    }
    removeAllListeners(name) {
      if (name === undefined) this.#listeners.clear()
      else this.#listeners.delete(name)
      return this
    }
    emit(name, ...values) {
      const listeners = this.#listeners.get(name) ?? []
      if (listeners.length === 0 && name === 'error') throw values[0]
      for (const listener of listeners) listener.apply(this, values)
      return listeners.length > 0
    }
    listeners(name) {
      return (this.#listeners.get(name) ?? []).map(
        (listener) => listener.listener ?? listener,
      )
    }
    listenerCount(name) {
      return (this.#listeners.get(name) ?? []).length
    }
    eventNames() {
      return [...this.#listeners.keys()]
    }
    setMaxListeners() {
      return this
    }
    static once(emitter, name) {
      return new Promise((resolve, reject) => {
        emitter.once(name, (...values) => resolve(values))
        if (name !== 'error') emitter.once('error', reject)
      })
    }
  }
  EventEmitter.EventEmitter = EventEmitter

  const sized = (chunk, encoding) =>
    typeof chunk === 'string' ? Buffer.from(chunk, encoding) : chunk

  class Stream extends EventEmitter {
    readable = true
    writable = true
    destroyed = false
    readableEnded = false
    writableEnded = false
    #queue = []
    #flowing = false
    #pending = Promise.resolve()
    constructor(options = {}) {
      super()
      this.options = options
      for (const name of [
        'read',
        'write',
        'transform',
        'flush',
        'final',
        'destroy',
      ]) {
        if (typeof options[name] === 'function')
          this[`_${name}`] = options[name]
      }
    }
    on(name, listener) {
      super.on(name, listener)
      if (name === 'data') this.resume()
      return this
    }
    push(chunk, encoding) {
      if (chunk === null) this.readableEnded = true
      else
        this.#queue.push(
          this.options.objectMode || this.options.readableObjectMode
            ? chunk
            : sized(chunk, encoding),
        )
      this.#drain()
      return true
    }
    #drain() {
      while (this.#flowing && this.#queue.length > 0)
        this.emit('data', this.#queue.shift())
      if (this.#queue.length === 0 && this.readableEnded && !this.ended) {
        this.ended = true
        later(() => {
          this.emit('end')
          this.emit('close')
        })
      }
    }
    read() {
      return this.#queue.shift() ?? null
    }
    resume() {
      this.#flowing = true
      later(() => {
        this.#drain()
        if (this._read && !this.readableEnded) this._read()
      })
      return this
    }
    pause() {
      this.#flowing = false
      return this
    }
    #step(run) {
      this.#pending = this.#pending.then(
        () =>
          new Promise((resolve) => {
            const done = (error, chunk) => {
              if (error) this.destroy(error)
              else if (chunk !== undefined && chunk !== null) this.push(chunk)
              resolve()
            }
            try {
              run(done)
            } catch (error) {
              done(error)
            }
          }),
      )
      return this.#pending
    }
    write(chunk, encoding, callback) {
      const after = typeof encoding === 'function' ? encoding : callback
      const data =
        this.options.objectMode || this.options.writableObjectMode
          ? chunk
          : sized(chunk, encoding)
      const step = this.#step((done) => {
        if (this._transform) this._transform(data, 'buffer', done)
        else if (this._write) this._write(data, 'buffer', done)
        else done(null, data)
      })
      if (after) step.then(() => after())
      return true
    }
    end(chunk, encoding, callback) {
      const after = [chunk, encoding, callback].find(
        (value) => typeof value === 'function',
      )
      if (chunk !== undefined && chunk !== null && typeof chunk !== 'function')
        this.write(chunk, encoding)
      this.writableEnded = true
      const close = this._flush ?? this._final
      const step = this.#step((done) =>
        close ? close.call(this, done) : done(),
      )
      step.then(() => {
        this.emit('finish')
        if (after) after()
        if (this._transform || !this._write) this.push(null)
        else this.emit('close')
      })
      return this
    }
    pipe(target) {
      this.on('data', (chunk) => target.write(chunk))
      this.on('end', () => target.end())
      return target
    }
    settled() {
      return this.#pending
    }
    destroy(error) {
      if (this.destroyed) return this
      this.destroyed = true
      const finish = (reason) => {
        if (reason) this.emit('error', reason)
        this.emit('close')
      }
      if (this._destroy) this._destroy(error ?? null, finish)
      else later(() => finish(error))
      return this
    }
    async *[Symbol.asyncIterator]() {
      const waiting = []
      let wake = () => {}
      let over = false
      let broken
      this.on('data', (chunk) => {
        waiting.push(chunk)
        wake()
      })
      const finish = (error) => {
        broken ??= error
        over = true
        wake()
      }
      this.once('end', () => finish())
      this.once('error', finish)
      while (true) {
        if (waiting.length > 0) yield waiting.shift()
        else if (broken) throw broken
        else if (over) return
        else await new Promise((resolve) => (wake = resolve))
      }
    }
    static from(values, options = { objectMode: true }) {
      const stream = new this(options)
      const run = async () => {
        for await (const value of values) stream.push(value)
        stream.push(null)
      }
      run().catch((error) => stream.destroy(error))
      return stream
    }
  }
  class Readable extends Stream {}
  class Writable extends Stream {}
  class Duplex extends Stream {}
  class Transform extends Stream {}
  class PassThrough extends Stream {}
  const pipeline = (...steps) => {
    const callback = typeof steps.at(-1) === 'function' ? steps.pop() : () => {}
    const all = steps.flat()
    let called = false
    const finish = (error) => {
      if (called) return
      called = true
      callback(error)
    }
    all.forEach((stream, index) => {
      stream.on('error', finish)
      if (index > 0) all[index - 1].pipe(stream)
    })
    all.at(-1).on('finish', () => finish())
    return all.at(-1)
  }
  const stream = Object.assign(Stream, {
    Stream,
    Readable,
    Writable,
    Duplex,
    Transform,
    PassThrough,
    pipeline,
  })

  const text = (options) =>
    typeof options === 'string' ? options : options?.encoding
  const disk = (action, path, detail) => {
    const reply = JSON.parse(
      host.disk(
        action,
        String(path?.href ? host.pathOf(path.href) : path),
        JSON.stringify(detail ?? {}),
      ),
    )
    if (reply.error) throw failure(reply.error)
    return reply.value
  }
  const kinds = ({ kind, size, modified, name }) => ({
    name,
    size,
    mtimeMs: modified,
    mtime: new Date(modified),
    isDirectory: () => kind === 'directory',
    isFile: () => kind === 'file',
    isSymbolicLink: () => kind === 'link',
  })
  const sync = {
    existsSync: (path) => disk('exists', path),
    accessSync: (path) => void disk('stat', path),
    statSync: (path) => kinds(disk('stat', path)),
    readFileSync: (path, options) => {
      const data = Buffer.from(disk('read', path), 'base64')
      return text(options) ? data.toString(text(options)) : data
    },
    writeFileSync: (path, data) =>
      void disk('write', path, { data: Buffer.from(data).toString('base64') }),
    appendFileSync: (path, data) =>
      void disk('append', path, { data: Buffer.from(data).toString('base64') }),
    readdirSync: (path, options) => {
      const entries = disk('list', path)
      return options?.withFileTypes
        ? entries.map(kinds)
        : entries.map(({ name }) => name)
    },
    mkdirSync: (path, options) =>
      void disk('mkdir', path, { recursive: options?.recursive === true }),
    rmSync: (path, options) =>
      void disk('remove', path, {
        recursive: options?.recursive === true,
        force: options?.force === true,
      }),
    unlinkSync: (path) => void disk('remove', path),
    renameSync: (path, target) =>
      void disk('rename', path, { target: String(target) }),
    copyFileSync: (path, target) =>
      void disk('copy', path, { target: String(target) }),
    chmodSync: (path, mode) => void disk('chmod', path, { mode }),
  }
  const promises = Object.fromEntries(
    Object.entries(sync).map(([name, run]) => [
      name.replace(/Sync$/, ''),
      async (...values) => run(...values),
    ]),
  )
  const callbacks = Object.fromEntries(
    Object.entries(promises).map(([name, run]) => [
      name,
      (...values) => {
        const callback = values.pop()
        run(...values).then(
          (value) => callback(null, value),
          (error) => callback(error),
        )
      },
    ]),
  )
  const createReadStream = (path) => {
    const made = new Readable()
    promises.readFile(path).then(
      (data) => {
        made.push(data)
        made.push(null)
      },
      (error) => made.destroy(error),
    )
    return made
  }
  const createWriteStream = (path) => {
    sync.writeFileSync(path, '')
    return new Writable({
      write(chunk, _encoding, done) {
        promises.appendFile(path, chunk).then(() => done(), done)
      },
    })
  }
  const fs = {
    ...sync,
    ...callbacks,
    existsSync: sync.existsSync,
    createReadStream,
    createWriteStream,
    promises,
  }

  const normalize = (path) => {
    const parts = []
    for (const part of path.split('/')) {
      if (part === '..' && parts.length > 0 && parts.at(-1) !== '..')
        parts.pop()
      else if (part === '..' && !path.startsWith('/')) parts.push(part)
      else if (part && part !== '.' && part !== '..') parts.push(part)
    }
    return (
      `${path.startsWith('/') ? '/' : ''}${parts.join('/')}${path.endsWith('/') && parts.length > 0 ? '/' : ''}` ||
      '.'
    )
  }
  const path = {
    sep: '/',
    delimiter: ':',
    normalize,
    join: (...parts) => normalize(parts.filter(Boolean).join('/')),
    resolve: (...parts) => {
      let whole = ''
      for (const part of [host.directory, ...parts])
        whole = part.startsWith('/') ? part : `${whole}/${part}`
      const made = normalize(whole)
      return made.length > 1 ? made.replace(/\/$/, '') : made
    },
    isAbsolute: (value) => value.startsWith('/'),
    basename: (value, ending = '') => {
      const name = value.replace(/\/+$/, '').split('/').pop()
      return ending && name !== ending && name.endsWith(ending)
        ? name.slice(0, -ending.length)
        : name
    },
    dirname: (value) => {
      const at = value.replace(/\/+$/, '').lastIndexOf('/')
      return at === -1 ? '.' : value.slice(0, at) || '/'
    },
    extname: (value) => /(?<=[^/])\.[^./]*$/.exec(value)?.[0] ?? '',
    relative: (from, to) => {
      const [one, two] = [path.resolve(from), path.resolve(to)].map((value) =>
        value.split('/').filter(Boolean),
      )
      let same = 0
      while (same < one.length && one[same] === two[same]) same += 1
      return [...one.slice(same).map(() => '..'), ...two.slice(same)].join('/')
    },
    parse: (value) => {
      const [base, ext] = [path.basename(value), path.extname(value)]
      return {
        root: value.startsWith('/') ? '/' : '',
        dir: path.dirname(value),
        base,
        ext,
        name: path.basename(value, ext),
      }
    },
  }
  path.posix = path

  const process = Object.assign(new EventEmitter(), {
    env: JSON.parse(host.environment),
    pid: host.pid,
    platform: host.platform,
    arch: host.arch,
    argv: [],
    version: host.version,
    versions: { node: host.version.slice(1) },
    cwd: () => host.directory,
    uptime: () => performance.now() / 1000,
    hrtime: Object.assign(
      () => {
        const now = performance.now()
        return [Math.floor(now / 1000), Math.floor((now % 1000) * 1e6)]
      },
      { bigint: () => BigInt(Math.floor(performance.now() * 1e6)) },
    ),
    nextTick: (callback, ...values) =>
      queueMicrotask(() => callback(...values)),
    memoryUsage: () => JSON.parse(host.memory()),
    exit: () => {
      throw new Error('A plugin cannot stop the server')
    },
  })

  const spawn = (command, values = [], options = {}) => {
    const child = Object.assign(new EventEmitter(), {
      stdout: new Readable(),
      stderr: new Readable(),
      killed: false,
      exitCode: null,
      signalCode: null,
    })
    const started = JSON.parse(
      host.spawn(
        JSON.stringify({
          command: String(command),
          values: values.map(String),
          directory: options.cwd,
          environment: options.env,
          shell: options.shell === true,
        }),
      ),
    )
    if (started.error) {
      later(() =>
        child.emit(
          'error',
          Object.assign(failure(started.error), {
            path: command,
            syscall: `spawn ${command}`,
          }),
        ),
      )
      return Object.assign(child, {
        kill: () => false,
        stdin: new Writable({ write: (_chunk, _encoding, done) => done() }),
      })
    }
    child.pid = started.pid
    child.kill = (signal = 'SIGTERM') => {
      child.killed = host.kill(started.id, signal)
      return child.killed
    }
    child.stdin = new Writable({
      write(chunk, _encoding, done) {
        host
          .feed(started.id, Buffer.from(chunk).toString('base64'))
          .then(() => done(), done)
      },
      final(done) {
        host.feed(started.id, null).then(() => done(), done)
      },
    })
    const follow = async () => {
      child.emit('spawn')
      while (true) {
        const { from, data, code, signal } = JSON.parse(
          await host.follow(started.id),
        )
        if (from) {
          child[from].push(Buffer.from(data, 'base64'))
          continue
        }
        Object.assign(child, { exitCode: code, signalCode: signal })
        child.stdout.push(null)
        child.stderr.push(null)
        child.emit('exit', code, signal)
        child.emit('close', code, signal)
        return
      }
    }
    later(follow)
    return child
  }
  const execFile = (command, values, options, callback) => {
    const finish =
      [values, options, callback].find(
        (value) => typeof value === 'function',
      ) ?? (() => {})
    const child = spawn(
      command,
      Array.isArray(values) ? values : [],
      typeof options === 'object' ? options : {},
    )
    const heard = { stdout: [], stderr: [] }
    for (const name of ['stdout', 'stderr'])
      child[name].on('data', (chunk) => heard[name].push(chunk))
    const said = (name) => Buffer.concat(heard[name]).toString()
    child.once('error', (error) => finish(error, '', ''))
    child.once('close', (code, signal) => {
      const error =
        code === 0
          ? null
          : Object.assign(
              new Error(`Command failed: ${command}\n${said('stderr')}`),
              { code, signal },
            )
      finish(error, said('stdout'), said('stderr'))
    })
    return child
  }
  const exec = (command, options, callback) =>
    execFile(
      command,
      [],
      { ...(typeof options === 'object' ? options : {}), shell: true },
      callback ?? options,
    )

  const hash = (kind, key) => {
    const parts = []
    const made = {
      update: (data, encoding) => {
        parts.push(sized(data, encoding))
        return made
      },
      digest: (encoding) => {
        const given = Buffer.concat(parts).toString('base64')
        const result = host.digest(
          kind.toLowerCase().replace('-', ''),
          given,
          key === undefined ? undefined : Buffer.from(key).toString('base64'),
        )
        if (result === undefined) throw new Error('Digest method not supported')
        const bytes = Buffer.from(result, 'base64')
        return encoding ? bytes.toString(encoding) : bytes
      },
    }
    return made
  }
  const randomBytes = (size) => Buffer.from(host.random(size), 'base64')
  const crypto = {
    randomUUID: () => host.uuid(),
    randomBytes,
    randomInt: (low, high) =>
      high === undefined
        ? Math.floor(Math.random() * low)
        : low + Math.floor(Math.random() * (high - low)),
    getRandomValues: (target) => {
      target.set(randomBytes(target.length))
      return target
    },
    createHash: (kind) => hash(kind),
    createHmac: (kind, key) => hash(kind, key),
  }

  class Headers {
    #values = new Map()
    constructor(init = {}) {
      for (const [name, value] of init[Symbol.iterator]
        ? init
        : Object.entries(init))
        this.append(name, value)
    }
    append(name, value) {
      const known = this.get(name)
      this.#values.set(
        name.toLowerCase(),
        known === null ? `${value}` : `${known}, ${value}`,
      )
    }
    set(name, value) {
      this.#values.set(name.toLowerCase(), `${value}`)
    }
    get(name) {
      return this.#values.get(name.toLowerCase()) ?? null
    }
    has(name) {
      return this.#values.has(name.toLowerCase())
    }
    delete(name) {
      this.#values.delete(name.toLowerCase())
    }
    entries() {
      return this.#values.entries()
    }
    forEach(callback) {
      this.#values.forEach((value, name) => callback(value, name, this))
    }
    [Symbol.iterator]() {
      return this.entries()
    }
  }
  const fetch = async (address, options = {}) => {
    const { body } = options
    const headers = new Headers(options.headers)
    if (body instanceof URLSearchParams && !headers.has('content-type')) {
      headers.set(
        'content-type',
        'application/x-www-form-urlencoded;charset=UTF-8',
      )
    }
    const sent =
      body === undefined || body === null
        ? null
        : sized(body instanceof URLSearchParams ? `${body}` : body)
    const request = {
      url: String(address),
      method: (options.method ?? 'GET').toUpperCase(),
      headers: [...headers],
      body: sent && Buffer.from(sent).toString('base64'),
      redirect: options.redirect ?? 'follow',
    }
    const reply = JSON.parse(await host.fetch(JSON.stringify(request)))
    if (reply.error)
      throw Object.assign(new TypeError('fetch failed'), {
        cause: failure(reply.error),
      })
    const data = Buffer.from(reply.body, 'base64')
    return {
      status: reply.status,
      ok: reply.status >= 200 && reply.status < 300,
      url: reply.url,
      headers: new Headers(reply.headers),
      body: Readable.from([data]),
      text: async () => data.toString(),
      json: async () => JSON.parse(data.toString()),
      arrayBuffer: async () => new Uint8Array(data).buffer,
      bytes: async () => new Uint8Array(data),
    }
  }
  const request = (scheme) => (target, given, callback) => {
    const options =
      typeof target === 'object' && !(target instanceof URL)
        ? target
        : typeof given === 'object'
          ? given
          : {}
    const heard = [given, callback].find((value) => typeof value === 'function')
    const address =
      options === target
        ? `${scheme}://${options.hostname ?? options.host}${options.port ? `:${options.port}` : ''}${options.path ?? '/'}`
        : target
    const parts = []
    const made = new Writable({
      write(chunk, _encoding, done) {
        parts.push(chunk)
        done()
      },
      final(done) {
        done()
        const body = parts.length > 0 ? Buffer.concat(parts) : undefined
        fetch(address, {
          method: options.method,
          headers: options.headers,
          body,
          redirect: 'manual',
        }).then(
          async (reply) => {
            const message = Readable.from([Buffer.from(await reply.bytes())])
            Object.assign(message, {
              statusCode: reply.status,
              headers: Object.fromEntries(reply.headers),
            })
            if (heard) heard(message)
            made.emit('response', message)
          },
          (error) => made.emit('error', error.cause ?? error),
        )
      },
    })
    return Object.assign(made, {
      setTimeout: () => made,
      abort: () => made.destroy(),
    })
  }
  const web = (scheme) => {
    const ask = request(scheme)
    const refuse = () => {
      throw new Error(
        'A plugin cannot open its own web server here. Use registerRoute instead.',
      )
    }
    return {
      request: ask,
      get: (...values) => ask(...values).end(),
      createServer: refuse,
      Agent: class Agent {},
    }
  }

  const inspect = (value) =>
    typeof value === 'string'
      ? value
      : (JSON.stringify(value, null, 2) ?? String(value))
  const util = {
    inspect,
    format: (first, ...values) => {
      const filled = String(first).replaceAll(/%[sdifjoO]/g, (mark) =>
        values.length > 0 ? inspect(values.shift()) : mark,
      )
      return [filled, ...values.map(inspect)].join(' ')
    },
    promisify:
      (run) =>
      (...values) =>
        new Promise((resolve, reject) =>
          run(...values, (error, value) =>
            error ? reject(error) : resolve(value),
          ),
        ),
    inherits: (child, parent) =>
      Object.setPrototypeOf(child.prototype, parent.prototype),
    TextEncoder,
    TextDecoder,
  }

  const url = {
    URL,
    URLSearchParams,
    fileURLToPath: (address) => host.pathOf(String(address)),
    pathToFileURL: (value) =>
      new URL(`file://${encodeURI(path.resolve(value))}`),
  }
  const os = {
    EOL: '\n',
    platform: () => host.platform,
    type: () => 'Linux',
    arch: () => host.arch,
    tmpdir: () => process.env.TMPDIR ?? '/tmp',
    homedir: () => process.env.HOME ?? '/root',
    hostname: () => host.hostname,
    cpus: () =>
      Array.from({ length: host.cores }, () => ({
        model: '',
        speed: 0,
        times: {},
      })),
  }
  const sleep = (delay, value) =>
    new Promise((resolve) => setTimeout(resolve, delay, value))
  const timers = {
    setTimeout,
    setInterval,
    setImmediate,
    clearTimeout,
    clearInterval,
    clearImmediate,
  }

  const tunnel = (() => {
    const folder = path.join(host.directory, 'plugins', '.bin')
    const bin = process.env.CLOUDFLARED_BIN ?? path.join(folder, 'cloudflared')
    const machine = { x64: 'amd64', arm64: 'arm64' }[host.arch]
    const install = async (target, version = 'latest') => {
      const base = 'https://github.com/cloudflare/cloudflared/releases'
      const part =
        version === 'latest' ? 'latest/download' : `download/${version}`
      const reply = await fetch(`${base}/${part}/cloudflared-linux-${machine}`)
      if (!reply.ok)
        throw new Error(
          `Could not download cloudflared: status ${reply.status}`,
        )
      sync.mkdirSync(path.dirname(target), { recursive: true })
      sync.writeFileSync(target, Buffer.from(await reply.bytes()))
      sync.chmodSync(target, 0o755)
      return target
    }
    return { bin, install }
  })()

  Object.assign(globalThis, { process, fetch, Headers })
  Object.defineProperty(globalThis, 'crypto', {
    value: crypto,
    writable: true,
    configurable: true,
  })
  globalThis.global = globalThis

  const cached = new Map()
  const load = (file) => {
    if (cached.has(file)) return cached.get(file).exports
    const module = { exports: {} }
    cached.set(file, module)
    const source = host.source(file)
    const [plain] = file.split('?')
    if (plain.endsWith('.json')) module.exports = JSON.parse(source)
    else {
      const run = new Function(
        'exports',
        'require',
        'module',
        '__filename',
        '__dirname',
        source,
      )
      run(module.exports, requireFrom(file), module, plain, path.dirname(plain))
    }
    return module.exports
  }
  const requireFrom = (base) => {
    const resolve = (name) => {
      const found = host.resolve(base, name)
      if (found === undefined)
        throw Object.assign(new Error(`Cannot find module '${name}'`), {
          code: 'MODULE_NOT_FOUND',
        })
      return found
    }
    const run = (name) => {
      const found = resolve(name)
      return found.startsWith('node:') ? modules[found.slice(5)] : load(found)
    }
    return Object.assign(run, { resolve })
  }

  const modules = {
    events: EventEmitter,
    stream,
    'stream/promises': { pipeline: util.promisify(pipeline) },
    fs,
    'fs/promises': promises,
    path,
    'path/posix': path,
    process,
    child_process: { spawn, exec, execFile },
    crypto,
    http: web('http'),
    https: web('https'),
    util,
    url,
    os,
    buffer: { Buffer },
    timers,
    'timers/promises': {
      setTimeout: sleep,
      setImmediate: (value) => sleep(1, value),
    },
    module: {
      createRequire: (base) =>
        requireFrom(
          String(base).startsWith('file:')
            ? host.pathOf(String(base))
            : String(base),
        ),
    },
    cloudflared: tunnel,
  }
  globalThis.__load = load
  return modules
})()
