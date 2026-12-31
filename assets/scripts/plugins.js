globalThis.__plugins = (() => {
  const server = globalThis.__server
  delete globalThis.__server
  const modules = globalThis.__modules
  const { events: EventEmitter, fs, path } = modules
  const reason = (error) =>
    error instanceof Error ? error.message : String(error)
  const log = (level, ...values) => {
    const category = values.length > 1 ? values.shift() : ''
    server.log(
      level,
      String(category ?? ''),
      values
        .map((value) =>
          value instanceof Error ? `${value}` : modules.util.inspect(value),
        )
        .join(' '),
    )
  }
  const read = (text) => {
    const reply = JSON.parse(text)
    if (reply.error) throw new Error(reply.error)
    return reply.value
  }
  const ask = async (name, ...values) =>
    read(await server.ask(name, JSON.stringify(values)))
  const state = (name, ...values) =>
    read(server.state(name, JSON.stringify(values)))
  const contexts = new Map()
  const shared = {
    options: {},
    about: {},
    front: null,
    playing: null,
    finding: null,
  }

  class PluginManager {
    #hooks = new Map()
    #owned = new Map()
    #loading = null
    constructor(live) {
      this.live = live
      this.loadedPlugins = new Map()
      this.pluginsDir = path.join(process.cwd(), 'plugins')
    }
    async load(type) {
      this.live.logger(
        'info',
        'PluginManager',
        `Initializing plugins in ${type} context...`,
      )
      fs.mkdirSync(this.pluginsDir, { recursive: true })
      for (const plugin of shared.options.plugins)
        await this.#open(plugin, type)
      this.live.logger(
        'info',
        'PluginManager',
        `Plugins processed for ${type}.`,
      )
    }
    registerHook(name, callback) {
      if (this.#loading)
        this.#owned.set(this.#loading, [
          ...(this.#owned.get(this.#loading) ?? []),
          { name, callback },
        ])
      this.#hooks.set(name, [...(this.#hooks.get(name) ?? []), callback])
      share()
    }
    unloadPlugin(name) {
      for (const { name: hook, callback } of this.#owned.get(name) ?? []) {
        const callbacks = [...(this.#hooks.get(hook) ?? [])]
        const at = callbacks.indexOf(callback)
        if (at !== -1) callbacks.splice(at, 1)
        this.#hooks.set(hook, callbacks)
      }
      this.#owned.delete(name)
      this.loadedPlugins.delete(name)
      this.live.logger('info', 'PluginManager', `Unloaded plugin: ${name}`)
      share()
    }
    async reloadPlugin(name, type) {
      const plugin = shared.options.plugins.find((known) => known.name === name)
      if (!plugin)
        throw new Error(`Plugin '${name}' not found in configuration.`)
      this.unloadPlugin(name)
      await this.#open(plugin, type, true)
    }
    callHook(name, ...values) {
      for (const callback of this.#hooks.get(name) ?? []) {
        try {
          callback(...values)
        } catch (error) {
          this.live.logger(
            'error',
            'PluginManager',
            `Error in hook '${name}': ${reason(error)}`,
          )
        }
      }
    }
    async callHookAsync(name, ...values) {
      const run = async (callback) => {
        try {
          await callback(...values)
        } catch (error) {
          this.live.logger(
            'error',
            'PluginManager',
            `Error in async hook '${name}': ${reason(error)}`,
          )
        }
      }
      await Promise.all((this.#hooks.get(name) ?? []).map(run))
    }
    hooked() {
      return [...this.#hooks]
        .filter(([, callbacks]) => callbacks.length > 0)
        .map(([name]) => name)
    }
    #describe(file, meta) {
      let about
      try {
        about = JSON.parse(fs.readFileSync(file, 'utf8'))
      } catch {
        return null
      }
      const given = (...values) =>
        values.find((value) => typeof value === 'string' && value.length > 0)
      meta.version = given(about.version) ?? meta.version
      meta.author = given(about.author, about.author?.name) ?? meta.author
      meta.topic =
        given(about.homepage, about.repository?.url, about.repository) ?? null
      return given(about.main) ?? null
    }
    #local(name, folder, meta) {
      const home = path.resolve(this.pluginsDir, folder || name)
      if (!fs.statSync(home).isDirectory()) return home
      const main = this.#describe(path.join(home, 'package.json'), meta)
      const typed = path.join(home, 'index.ts')
      return main
        ? path.join(home, main)
        : fs.existsSync(typed)
          ? typed
          : path.join(home, 'index.js')
    }
    #installed(name, meta) {
      const entry = server.locate(path.join(process.cwd(), 'index.js'), name)
      if (entry === undefined || entry.startsWith('node:')) return null
      let folder = path.dirname(entry)
      while (
        folder !== '/' &&
        !fs.existsSync(path.join(folder, 'package.json'))
      )
        folder = path.dirname(folder)
      this.#describe(path.join(folder, 'package.json'), meta)
      return entry
    }
    async #open(
      { name, source, path: folder, package: packageName },
      type,
      again = false,
    ) {
      if (!name || name.trim().length === 0) return
      const known = this.loadedPlugins.get(name)
      if (!again && known)
        return this.#run(known.module, name, type, known.meta)
      try {
        const meta = { name, version: '0.0.0', author: 'Unknown', topic: null }
        const entry =
          source === 'local'
            ? this.#local(name, folder, meta)
            : source === 'npm'
              ? this.#installed(packageName || name, meta)
              : undefined
        if (entry === null)
          return this.live.logger(
            'warn',
            'PluginManager',
            `NPM package '${packageName || name}' not found.`,
          )
        if (entry === undefined) return
        if (!fs.existsSync(entry))
          throw new Error(`Cannot find module '${entry}'`)
        const module = await import(
          `${entry}?context=${type}${again ? `&t=${Date.now()}` : ''}`
        )
        if (typeof module.default !== 'function')
          throw new Error(
            `Plugin '${name}' entry point must export a default function.`,
          )
        this.loadedPlugins.set(name, {
          name,
          path: entry,
          module: { default: module.default },
          meta,
        })
        this.#loading = name
        try {
          await this.#run(module, name, type, meta)
        } finally {
          this.#loading = null
        }
        const topic = meta.topic ? ` | \x1b[34mTopic:\x1b[0m ${meta.topic}` : ''
        const credit = `[\x1b[36m${meta.author}\x1b[0m] \x1b[1m\x1b[32m${name}\x1b[0m \x1b[33mv${meta.version}\x1b[0m${topic}`
        this.live.logger(
          'info',
          'PluginManager',
          `${again ? 'Reloaded' : 'Loaded'}: ${credit}`,
        )
      } catch (error) {
        this.live.logger(
          'error',
          'PluginManager',
          `Failed to load plugin '${name}': ${reason(error)}`,
        )
      }
      share()
    }
    async #run(module, name, type, meta) {
      const settings = shared.options.pluginConfig?.[name] || {}
      try {
        await module.default(this.live, settings, {
          type,
          workerId: process.pid,
          pluginName: name,
          meta,
        })
      } catch (error) {
        this.live.logger(
          'error',
          'PluginManager',
          `Error executing plugin '${name}' in '${type}' context: ${reason(error)}`,
        )
      }
    }
  }

  class OwnMap extends Map {
    own = new Map()
    constructor(given, wrap) {
      super()
      for (const name of given) super.set(name, wrap(name))
    }
    set(name, value) {
      super.set(name, value)
      this.own?.set(name, value)
      share()
      return this
    }
    delete(name) {
      this.own.delete(name)
      share()
      return super.delete(name)
    }
  }
  class Patterns extends Array {
    push(...entries) {
      const length = super.push(...entries)
      share()
      return length
    }
    unshift(...entries) {
      for (const entry of entries) entry.ahead = true
      const length = super.unshift(...entries)
      share()
      return length
    }
  }
  const builtIn = (name) => ({
    sourceName: name,
    search: (query, _source, kind) =>
      ask('source.search', name, query, kind ?? 'track'),
    resolve: (url) => ask('source.resolve', name, url),
    getTrackUrl: (track, itag, refresh, unchecked) =>
      ask(
        'source.url',
        track,
        itag ?? null,
        refresh === true,
        unchecked === true,
      ),
    getChapters: (track) => ask('source.chapters', track),
  })
  const pluginSource = (place, term) => {
    const { sourceMap, searchAliasMap } = shared[place].sources
    return searchAliasMap.own.get(term) ?? sourceMap.own.get(term)
  }
  class Sources {
    constructor(live, { names, terms }) {
      this.live = live
      this.sources = new OwnMap(names, builtIn)
      this.sourceMap = new OwnMap(names, builtIn)
      this.searchAliasMap = new OwnMap(terms, builtIn)
      this.patternMap = new Patterns()
    }
    search(term, query) {
      return ask('search', term, query)
    }
    searchWithDefault(query) {
      return ask('search.default', query)
    }
    unifiedSearch(query) {
      return ask('search.unified', query)
    }
    resolve(url) {
      return ask('resolve', url)
    }
    getTrackUrl(track, itag, refresh, _upscaling, unchecked) {
      return ask(
        'url',
        track,
        itag ?? null,
        refresh === true,
        unchecked === true,
      )
    }
    getChapters(track) {
      return track.info ? ask('source.chapters', track.info) : []
    }
    getAllSources() {
      return [...this.sources.values()]
    }
    getSource(name) {
      return this.sourceMap.get(name) || null
    }
    getEnabledSourceNames() {
      return Object.keys(shared.options.sources ?? {}).filter(
        (name) => shared.options.sources[name]?.enabled,
      )
    }
  }

  const COMMANDS = [
    'play',
    'preload',
    'clearNextTrack',
    'stop',
    'pause',
    'seek',
    'volume',
    'setFilters',
    'setFading',
    'setCrossfade',
    'setLoudnessNormalizer',
    'setDucking',
    'updateVoice',
    'toJSON',
    'getMixes',
    'removeMix',
    'updateMix',
    'getSponsorBlock',
    'subscribeLyrics',
    'unsubscribeLyrics',
  ]
  const playersOf = (sessionId) => {
    const run = (type, guildId, rest = {}) =>
      ask('execute', type, { sessionId, guildId, ...rest })
    const listed = () =>
      state('sessions').find(({ id }) => id === sessionId)?.guilds ?? []
    const player = (guildId) => ({
      guildId,
      sessionId,
      ...state('player', sessionId, guildId),
    })
    return {
      sessionId,
      ...Object.fromEntries(
        COMMANDS.map((command) => [
          command,
          (guildId, ...args) =>
            run('playerCommand', guildId, { command, args }),
        ]),
      ),
      create: (guildId, voice) =>
        run('createPlayer', guildId, {
          userId: state('sessions').find(({ id }) => id === sessionId)?.userId,
          voice,
        }),
      destroy: (guildId) => run('destroyPlayer', guildId),
      get: (guildId) =>
        listed().includes(guildId) ? player(guildId) : undefined,
      get players() {
        return new Map(
          listed().map((guildId) => [
            `${sessionId}:${guildId}`,
            player(guildId),
          ]),
        )
      },
    }
  }
  const sessionOf = ({ id, userId }) => ({
    id,
    userId,
    players: playersOf(id),
    socket: {
      send: (data) =>
        server.post('session.send', JSON.stringify([id, String(data)])),
    },
    queueOrSend: (data) =>
      server.post('session.send', JSON.stringify([id, String(data)])),
  })
  const sessions = {
    get: (id) =>
      state('sessions')
        .filter((session) => session.id === id)
        .map(sessionOf)[0],
    has: (id) => state('sessions').some((session) => session.id === id),
    values: () => state('sessions').map(sessionOf).values(),
    keys: () =>
      state('sessions')
        .map(({ id }) => id)
        .values(),
    get activeSessions() {
      return new Map(
        state('sessions').map((session) => [session.id, sessionOf(session)]),
      )
    },
    [Symbol.iterator]: () => sessions.values(),
  }
  const worker = {
    id: 1,
    ready: true,
    process: { pid: process.pid, connected: true },
  }
  const workerManager = {
    workers: [worker],
    getBestWorker: () => worker,
    getWorkerForGuild: () => worker,
    isGuildAssigned: (key) => state('player', ...key.split(':')) !== null,
    execute: (_worker, type, payload) => ask('execute', type, payload ?? {}),
  }
  const storage = (name) => ({
    get: (key) => state(`${name}.get`, key),
    set: (key, value, lifetime) =>
      state(`${name}.set`, key, value, lifetime ?? 0),
  })

  class Shared extends EventEmitter {
    constructor(category, quiet = false) {
      super()
      this.category = category
      const { options } = shared
      this.options = quiet
        ? { ...options, logging: { ...options.logging, level: 'warn' } }
        : options
      this.logger = (level, ...values) => {
        if (!quiet || level === 'warn' || level === 'error')
          log(level, ...values)
      }
      this.sessions = sessions
      this.sources = null
      this.workerManager = null
      this.lyrics = {
        loadLyrics: (track, language, skip) =>
          ask('lyrics', track.info ?? track, language ?? null, skip === true),
      }
      this.meanings = {
        loadMeaning: (track, language) =>
          ask('meaning', track.info ?? track, language ?? 'en'),
      }
      this.credentialManager = storage('credentials')
      this.trackCacheManager = storage('tracks')
      this.routePlanner = {
        getIP: () => state('route.next'),
        banIP: (address) => state('route.ban', address),
        freeIP: (address) => state('route.free', address),
        freeAll: () => state('route.freeAll'),
      }
      this.statsManager = { getSnapshot: () => state('stats') }
      this.connectionManager = {
        get status() {
          return state('connection').status
        },
        get metrics() {
          return state('connection').metrics
        },
      }
      this.extensions = {
        filters: new Map(),
        routes: [],
        middlewares: [],
        trackModifiers: [],
        wsInterceptors: [],
        audioInterceptors: [],
        playerInterceptors: [],
        workerInterceptors: [],
      }
      this.pluginManager = new PluginManager(this)
    }
    get statistics() {
      return state('statistics')
    }
    noted(message) {
      log('info', this.category, message)
      share()
    }
  }
  class Runner extends Shared {
    registerSource(name, source) {
      if (!this.sources) {
        const missing =
          this.category === 'Worker'
            ? 'sources manager not ready'
            : 'source manager not available'
        return log(
          'warn',
          this.category,
          `Cannot register source (${missing}).`,
        )
      }
      this.sources.sources.set(name, source)
      log('info', this.category, `Registered custom source: ${name}`)
    }
    registerFilter(name, filter) {
      this.extensions.filters.set(name, filter)
      this.noted(`Registered custom filter: ${name}`)
    }
    registerAudioInterceptor(interceptor) {
      this.extensions.audioInterceptors.push(interceptor)
      this.noted('Registered custom audio interceptor')
    }
  }
  class Front extends Runner {
    constructor() {
      super('Server')
      this.version = shared.about.version
      this.gitInfo = shared.about.git
    }
    registerRoute(method, address, handler) {
      this.extensions.routes.push({ method, path: address, handler })
      this.noted(`Registered custom route: ${method} ${address}`)
    }
    registerMiddleware(run) {
      this.extensions.middlewares.push(run)
      this.noted('Registered custom REST interceptor (middleware)')
    }
    registerTrackModifier(run) {
      this.extensions.trackModifiers.push(run)
      this.noted('Registered custom track info modifier')
    }
    registerWebSocketInterceptor(run) {
      this.extensions.wsInterceptors.push(run)
      this.noted('Registered custom WebSocket interceptor')
    }
    registerPlayerInterceptor(run) {
      this.extensions.playerInterceptors.push(run)
      this.noted('Registered custom player interceptor')
    }
  }
  class Worker extends Runner {
    constructor() {
      super('Worker')
    }
    registerWorkerInterceptor(run) {
      this.extensions.workerInterceptors.push(run)
      this.noted('Registered worker command interceptor')
    }
  }

  const share = () => {
    const { front, playing, finding } = shared
    if (!front) return
    const added = (place) => {
      const { sources } = shared[place]
      if (!sources) return {}
      const { sourceMap, searchAliasMap, patternMap } = sources
      return {
        names: [...sourceMap.own.keys()],
        terms: [...searchAliasMap.own.keys()],
        patterns: patternMap.length,
      }
    }
    const hooks = [
      ...front.pluginManager.hooked().map((name) => `front.${name}`),
      ...playing.pluginManager.hooked().map((name) => `playing.${name}`),
      ...finding.pluginManager.hooked().map((name) => `finding.${name}`),
    ]
    const size = (context, name) => context.extensions[name].length
    server.know(
      JSON.stringify({
        hooks,
        plugins: [...front.pluginManager.loadedPlugins.values()].map(
          ({ name, path: file, meta }) => ({
            name,
            version: meta.version,
            author: meta.author,
            path: file,
          }),
        ),
        routes: front.extensions.routes.map(({ method, path: address }) => ({
          method: method || null,
          path: address,
        })),
        middlewares: size(front, 'middlewares'),
        trackModifiers: size(front, 'trackModifiers'),
        wsInterceptors: size(front, 'wsInterceptors'),
        playerInterceptors: size(front, 'playerInterceptors'),
        workerInterceptors: size(playing, 'workerInterceptors'),
        audioInterceptors: size(playing, 'audioInterceptors'),
        filters: [...playing.extensions.filters].map(([name, filter]) => ({
          name,
          priority: filter.priority ?? 99,
          asks: typeof filter.isActive === 'function',
        })),
        sources: { playing: added('playing'), finding: added('finding') },
      }),
    )
  }

  class ServerResponse extends modules.stream.Writable {
    statusCode = 200
    statusMessage = ''
    headersSent = false
    #headers = new Map()
    constructor(id) {
      super({
        write: (chunk, _encoding, done) => {
          server
            .part(
              id,
              JSON.stringify({ data: Buffer.from(chunk).toString('base64') }),
            )
            .then(() => done(), done)
        },
        final: (done) => {
          server
            .part(id, JSON.stringify({ end: true }))
            .then(() => done(), done)
        },
      })
      this.id = id
    }
    setHeader(name, value) {
      if (this.headersSent)
        throw new Error('Cannot set headers after they are sent to the client')
      this.#headers.set(name.toLowerCase(), [name, value])
      return this
    }
    getHeader(name) {
      return this.#headers.get(name.toLowerCase())?.[1]
    }
    getHeaders() {
      return Object.fromEntries(
        [...this.#headers].map(([name, [, value]]) => [name, value]),
      )
    }
    getHeaderNames() {
      return [...this.#headers.keys()]
    }
    hasHeader(name) {
      return this.#headers.has(name.toLowerCase())
    }
    removeHeader(name) {
      this.#headers.delete(name.toLowerCase())
    }
    pairs() {
      return [...this.#headers.values()].flatMap(([name, value]) =>
        [value].flat().map((one) => [name, `${one}`]),
      )
    }
    begin(rest = {}) {
      if (this.headersSent) return
      this.headersSent = true
      const head = { status: this.statusCode, headers: this.pairs(), ...rest }
      server.post('response.head', JSON.stringify([this.id, head]))
    }
    writeHead(status, message, headers) {
      if (this.headersSent)
        throw new Error(
          'Cannot write headers after they are sent to the client',
        )
      this.statusCode = status
      const given = typeof message === 'object' ? message : headers
      for (const [name, value] of Array.isArray(given)
        ? given
        : Object.entries(given ?? {}))
        this.setHeader(name, value)
      this.begin()
      return this
    }
    flushHeaders() {
      this.begin()
    }
    write(chunk, encoding, callback) {
      this.begin()
      return super.write(chunk, encoding, callback)
    }
    end(chunk, encoding, callback) {
      if (this.writableEnded) return this
      this.begin()
      return super.end(chunk, encoding, callback)
    }
    answer(data, status) {
      this.statusCode = status
      this.begin({ json: data })
      super.end()
    }
  }
  const sendResponse = (_request, response, data, status, trace = false) => {
    if (!data) {
      response.writeHead(status)
      return void response.end()
    }
    const { trace: traced, ...rest } = data
    response.answer(
      typeof data === 'object' && !Array.isArray(data) && traced && !trace
        ? rest
        : data,
      status,
    )
  }

  const open = new Map()
  const exchange = (id, given) => {
    if (!open.has(id)) {
      const request = Object.assign(new modules.stream.Readable(), {
        method: given.method,
        url: given.url,
        headers: given.headers,
        httpVersion: '1.1',
        socket: { remoteAddress: given.address, remotePort: given.port },
      })
      request.connection = request.socket
      open.set(id, {
        request,
        response: new ServerResponse(id),
        url: new URL(given.url, `http://${given.headers.host ?? 'localhost'}`),
      })
    }
    return open.get(id)
  }
  const outcome = ({ response }, handled) => ({
    handled: handled || response.headersSent,
    ended: response.writableEnded,
    headers: response.pairs(),
  })

  const modified = (data) => {
    if (!data || typeof data !== 'object') return data
    if (Array.isArray(data)) return data.map(modified)
    const made = { ...data }
    if ('info' in made && made.encoded !== undefined) {
      for (const modifier of shared.front.extensions.trackModifiers) {
        try {
          modifier(made)
        } catch (error) {
          log(
            'error',
            'PluginManager',
            `Track modifier error: ${reason(error)}`,
          )
        }
      }
    }
    for (const key in made)
      if (typeof made[key] === 'object' && key !== 'info')
        made[key] = modified(made[key])
    return made
  }

  class Socket extends EventEmitter {
    guildId = undefined
    constructor(id, client) {
      super()
      this.id = id
      this.client = client
    }
    send(data) {
      const binary = typeof data !== 'string'
      server.post(
        'socket.send',
        JSON.stringify([
          this.id,
          binary ? Buffer.from(data).toString('base64') : data,
          binary,
        ]),
      )
    }
    close(code = 1000, message = '') {
      server.post(
        'socket.close',
        JSON.stringify([this.id, code, String(message)]),
      )
    }
    terminate() {
      this.close(1006)
    }
    ping() {
      server.post('socket.ping', JSON.stringify([this.id]))
    }
  }
  const sockets = new Map()
  const guarded = (socket) => {
    const listen = socket.on.bind(socket)
    socket.on = (event, listener) => {
      if (event !== 'message') return listen(event, listener)
      return listen(event, async (raw) => {
        let parsed = raw
        try {
          parsed = JSON.parse(raw.toString())
        } catch {}
        for (const interceptor of shared.front.extensions.wsInterceptors) {
          if (
            (await interceptor(shared.front, socket, parsed, socket.client)) ===
            true
          )
            return
        }
        shared.front.pluginManager.callHook(
          'onWebSocketMessage',
          socket,
          parsed,
          socket.guildId,
        )
        listener(raw)
      })
    }
  }

  const streams = new Map()
  const take = (stream) => {
    const pieces = []
    for (let piece = stream.read(); piece !== null; piece = stream.read())
      pieces.push(piece)
    return Buffer.concat(pieces)
  }
  const pass = async (id, data, ends) => {
    const stream = streams.get(id)
    let chunk = data
    for (const link of stream.links) {
      if (chunk.length > 0) link.write(chunk)
      if (ends) link.end()
      await link.settled()
      if (stream.broken) throw stream.broken
      chunk = take(link)
    }
    return chunk.toString('base64')
  }

  return {
    start: async ({ options, about, clustered, specialized }) => {
      Object.assign(shared, { options, about })
      shared.front = new Front()
      shared.playing = clustered ? new Worker() : shared.front
      const { silentLogs } = options.cluster.specializedSourceWorker ?? {}
      shared.finding = specialized
        ? new Shared('Source', silentLogs === true)
        : shared.playing
      contexts.set('master', shared.front)
      contexts.set(clustered ? 'voice-worker' : 'worker', shared.playing)
      if (specialized) {
        contexts.set('source-worker', new Shared('Source'))
        contexts.set('micro-worker', shared.finding)
      }
      if (clustered) shared.front.workerManager = workerManager
      share()
      await shared.front.pluginManager.load('master')
    },
    follow: async (known) => {
      const { front, playing } = shared
      const separate = playing !== front
      if (separate) playing.sources = new Sources(playing, known)
      for (const [type, context] of contexts)
        if (type !== 'master') await context.pluginManager.load(type)
      for (const context of contexts.values()) {
        if (context !== front || !separate)
          context.sources ??= new Sources(context, known)
      }
      share()
    },
    hook: (place, name, values) =>
      void shared[place].pluginManager.callHook(name, ...values),
    arrive: (id, given) => {
      const known = exchange(id, given)
      shared.front.pluginManager.callHook(
        'onRESTRequest',
        known.request,
        known.response,
      )
      return outcome(known, false)
    },
    filter: async (id, given) => {
      const known = exchange(id, given)
      for (const middleware of shared.front.extensions.middlewares) {
        if (
          (await middleware(
            shared.front,
            known.request,
            known.response,
            known.url,
          )) === true
        )
          return outcome(known, true)
      }
      return outcome(known, false)
    },
    route: (id, given, body) => {
      const { request, response, url } = exchange(id, given)
      request.body = body ?? undefined
      const { handler } = shared.front.extensions.routes.find(
        (route) => route.path === url.pathname,
      )
      const lost = (error) =>
        log(
          'error',
          'Server',
          `Unhandled Promise Rejection at: [object Promise], reason: ${error}`,
        )
      try {
        Promise.resolve(
          handler(shared.front, request, response, sendResponse, url),
        ).catch(lost)
      } catch (error) {
        log(
          'error',
          'Server',
          `Failed to handle HTTP request: ${reason(error)}`,
        )
        if (!response.headersSent)
          response.writeHead(500, { 'Content-Type': 'text/plain' })
        response.end('Internal Server Error')
      }
    },
    leave: (id) => {
      const known = open.get(id)
      open.delete(id)
      if (known) known.response.emit('close')
    },
    modify: (data) => modified(data),
    connect: (id, client, previous) => {
      const socket = new Socket(id, client)
      sockets.set(id, socket)
      shared.front.pluginManager.callHook(
        'onWebSocketConnect',
        socket,
        client,
        previous ?? undefined,
      )
      guarded(socket)
    },
    message: (id, text, binary) =>
      void sockets
        .get(id)
        ?.emit('message', binary ? Buffer.from(text, 'base64') : text, binary),
    disconnect: (id, code, message) => {
      const socket = sockets.get(id)
      sockets.delete(id)
      if (!socket) return
      shared.front.pluginManager.callHook(
        'onWebSocketClose',
        socket,
        code,
        message,
      )
      socket.emit('close', code, message)
    },
    playerCommand: async (action, guildId, values) => {
      for (const interceptor of shared.front.extensions.playerInterceptors) {
        try {
          const result = await interceptor(action, guildId, values)
          if (result !== null && result !== undefined && result !== false)
            return { handled: true, result }
        } catch (error) {
          log(
            'error',
            'PlayerManager',
            `Interceptor error for ${action}: ${reason(error)}`,
          )
        }
      }
      return { handled: false, values }
    },
    workerCommand: async (type, payload) => {
      for (const interceptor of shared.playing.extensions.workerInterceptors) {
        try {
          if ((await interceptor(type, payload)) === true)
            return { blocked: true }
        } catch (error) {
          log('error', 'Worker', `Interceptor error: ${reason(error)}`)
        }
      }
      return { blocked: false, payload }
    },
    match: (place, address, ahead) => {
      const { patternMap, sourceMap } = shared[place].sources
      const found = patternMap.find(
        (entry) =>
          (entry.ahead === true) === ahead && entry.regex.test(address),
      )
      return found && sourceMap.has(found.sourceName) ? found.sourceName : null
    },
    search: async (place, term, query, kind) => {
      const { sourceMap } = shared[place].sources
      const name = pluginSource(place, term)
        .constructor.name.replace('Source', '')
        .toLowerCase()
      log('debug', 'Sources', `Searching on ${name} (${kind}) for: "${query}"`)
      shared[place].pluginManager.callHook('onSearch', query, term, kind)
      const instance = sourceMap.get(name)
      if (typeof instance?.search !== 'function')
        throw new Error(`Source ${name} not found or does not support search`)
      return instance.search(query, term, kind)
    },
    source: async (place, name, method, ...values) => {
      const instance = shared[place].sources.sourceMap.get(name)
      if (typeof instance?.[method] !== 'function') {
        if (method === 'getChapters') return []
        throw new Error(
          `Source ${name} not found or does not support ${method}`,
        )
      }
      return instance[method](...values)
    },
    listen: async (place, id, name, ...values) => {
      const instance = shared[place].sources.sourceMap.get(name)
      if (typeof instance?.loadStream !== 'function')
        throw new Error(
          `Source ${name} not found or does not support loadStream`,
        )
      const { stream, type, exception } = await instance.loadStream(...values)
      if (exception) throw new Error(exception.message)
      const carry = async () => {
        for await (const chunk of stream) {
          if (
            !(await server.part(
              id,
              JSON.stringify({ data: Buffer.from(chunk).toString('base64') }),
            ))
          )
            return void stream.destroy?.()
        }
        await server.part(id, JSON.stringify({ end: true }))
      }
      carry().catch((error) =>
        server.part(id, JSON.stringify({ broken: reason(error) })),
      )
      return type ?? null
    },
    tune: (id, settings) => {
      const kept = streams.get(id) ?? { links: [], active: new Set() }
      streams.set(id, kept)
      kept.active.clear()
      for (const [name, filter] of shared.playing.extensions.filters) {
        if (settings[name]) filter.update?.(settings)
        if (settings[name] || filter.isActive?.()) kept.active.add(name)
      }
    },
    process: (id, name, data) => {
      const filter = shared.playing.extensions.filters.get(name)
      if (
        !filter ||
        !streams.get(id)?.active.has(name) ||
        filter.isActive?.() === false
      )
        return null
      return Buffer.from(filter.process(Buffer.from(data, 'base64'))).toString(
        'base64',
      )
    },
    rest: (id, name) => {
      const filter = shared.playing.extensions.filters.get(name)
      const left = streams.get(id)?.active.has(name) ? filter?.flush?.() : null
      return left && left.length > 0
        ? Buffer.from(left).toString('base64')
        : null
    },
    attach: (id) => {
      const kept = streams.get(id) ?? { links: [], active: new Set() }
      streams.set(id, kept)
      for (const factory of shared.playing.extensions.audioInterceptors) {
        try {
          const link = factory()
          if (!link) continue
          link.on('error', (error) => (kept.broken = error))
          kept.links.push(link)
        } catch (error) {
          log(
            'error',
            'StreamProcessor',
            `Audio interceptor error: ${reason(error)}`,
          )
        }
      }
      return kept.links.length > 0
    },
    pass: (id, data) => pass(id, Buffer.from(data, 'base64'), false),
    finish: (id) => pass(id, Buffer.alloc(0), true),
    detach: (id) => {
      const kept = streams.get(id)
      streams.delete(id)
      for (const link of kept?.links ?? []) link.destroy()
      if (kept)
        for (const filter of shared.playing.extensions.filters.values())
          filter.destroy?.()
    },
    shutdown: () => void shared.front.emit('shutdown'),
  }
})()
