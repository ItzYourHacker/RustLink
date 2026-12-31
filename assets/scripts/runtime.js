;(() => {
  const host = globalThis.__host
  delete globalThis.__host
  const define = (values) => {
    for (const [name, value] of Object.entries(values)) {
      Object.defineProperty(globalThis, name, {
        value,
        writable: true,
        configurable: true,
      })
    }
  }

  class Timeout {
    constructor(run, delay, repeat) {
      this.live = true
      this.hasRef = () => true
      const wait = Math.max(1, Number(delay) || 1)
      const tick = async () => {
        do {
          await host.sleep(wait)
          if (this.live) run()
        } while (repeat && this.live)
      }
      tick()
    }
    ref() {
      return this
    }
    unref() {
      return this
    }
  }
  const stop = (timer) => {
    if (timer) timer.live = false
  }
  const guarded = (callback, values) => () => {
    try {
      callback(...values)
    } catch (error) {
      host.log('error', 'Script', String(error?.stack ?? error))
    }
  }

  class TextEncoder {
    encoding = 'utf-8'
    encode(text = '') {
      return host.encode(String(text))
    }
  }
  class TextDecoder {
    encoding = 'utf-8'
    decode(bytes) {
      if (bytes === undefined) return ''
      return host.decode(
        bytes instanceof Uint8Array
          ? bytes
          : new Uint8Array(bytes.buffer ?? bytes),
      )
    }
  }

  class URLSearchParams {
    #pairs = []
    constructor(init = '') {
      if (typeof init === 'string')
        this.#pairs = JSON.parse(host.query(init.replace(/^\?/, '')))
      else if (init)
        this.#pairs = [
          ...(init[Symbol.iterator] ? init : Object.entries(init)),
        ].map(([k, v]) => [`${k}`, `${v}`])
    }
    get(name) {
      return this.#pairs.find(([key]) => key === name)?.[1] ?? null
    }
    getAll(name) {
      return this.#pairs
        .filter(([key]) => key === name)
        .map(([, value]) => value)
    }
    has(name) {
      return this.#pairs.some(([key]) => key === name)
    }
    set(name, value) {
      const at = this.#pairs.findIndex(([key]) => key === name)
      if (at === -1) return this.append(name, value)
      this.#pairs = this.#pairs.filter(
        ([key], index) => key !== name || index === at,
      )
      this.#pairs[at] = [name, `${value}`]
    }
    append(name, value) {
      this.#pairs.push([`${name}`, `${value}`])
    }
    delete(name) {
      this.#pairs = this.#pairs.filter(([key]) => key !== name)
    }
    forEach(callback) {
      for (const [key, value] of this.#pairs) callback(value, key, this)
    }
    entries() {
      return this.#pairs.map((pair) => [...pair]).values()
    }
    keys() {
      return this.#pairs.map(([key]) => key).values()
    }
    values() {
      return this.#pairs.map(([, value]) => value).values()
    }
    [Symbol.iterator]() {
      return this.entries()
    }
    toString() {
      return this.#pairs
        .map((pair) =>
          pair
            .map((part) => encodeURIComponent(part).replaceAll('%20', '+'))
            .join('='),
        )
        .join('&')
    }
  }
  class URL {
    constructor(address, base) {
      const parts = host.url(
        `${address}`,
        base === undefined ? undefined : `${base}`,
      )
      if (!parts) throw new TypeError('Invalid URL')
      Object.assign(this, JSON.parse(parts))
      this.searchParams = new URLSearchParams(this.search)
    }
    toString() {
      const query = this.searchParams.toString()
      return `${this.href.split(/[?#]/)[0]}${query ? `?${query}` : ''}${this.hash}`
    }
    toJSON() {
      return this.toString()
    }
  }

  const binary = {
    base64: (text) =>
      atob(text.replaceAll('-', '+').replaceAll('_', '/').replace(/=+$/, '')),
    hex: (text) =>
      (text.match(/../g) ?? [])
        .map((pair) => String.fromCharCode(Number.parseInt(pair, 16)))
        .join(''),
  }
  class Buffer extends Uint8Array {
    static from(value, encoding = 'utf8', length) {
      if (typeof value === 'string') {
        if (encoding === 'utf8' || encoding === 'utf-8')
          return Buffer.view(host.encode(value))
        const read = binary[encoding === 'base64url' ? 'base64' : encoding]
        const text = read ? read(value) : value
        const made = new Buffer(text.length)
        for (let index = 0; index < text.length; index++)
          made[index] = text.charCodeAt(index)
        return made
      }
      if (value instanceof ArrayBuffer)
        return new Buffer(value, encoding === 'utf8' ? 0 : encoding, length)
      const made = new Buffer(value.length)
      made.set(value)
      return made
    }
    static view(bytes) {
      return new Buffer(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    }
    static alloc(size, fill = 0) {
      return new Buffer(size).fill(fill)
    }
    static allocUnsafe(size) {
      return new Buffer(size)
    }
    static isBuffer(value) {
      return value instanceof Buffer
    }
    static byteLength(value) {
      return typeof value === 'string'
        ? host.encode(value).length
        : value.byteLength
    }
    static concat(
      parts,
      size = parts.reduce((sum, part) => sum + part.length, 0),
    ) {
      const whole = Buffer.alloc(size)
      let at = 0
      for (const part of parts) {
        const kept = part.subarray(0, size - at)
        whole.set(kept, at)
        at += kept.length
      }
      return whole
    }
    static get [Symbol.species]() {
      return Buffer
    }
    get #view() {
      return new DataView(this.buffer, this.byteOffset, this.byteLength)
    }
    slice(start, end) {
      return this.subarray(start, end)
    }
    copy(target, at = 0, start = 0, end = this.length) {
      const part = this.subarray(
        start,
        Math.min(end, start + target.length - at),
      )
      target.set(part, at)
      return part.length
    }
    equals(other) {
      return (
        this.length === other.length &&
        this.every((byte, index) => byte === other[index])
      )
    }
    readInt16LE(at = 0) {
      return this.#view.getInt16(at, true)
    }
    writeInt16LE(value, at = 0) {
      this.#view.setInt16(at, value, true)
      return at + 2
    }
    readUInt32BE(at = 0) {
      return this.#view.getUint32(at)
    }
    writeUInt32BE(value, at = 0) {
      this.#view.setUint32(at, value)
      return at + 4
    }
    readUInt32LE(at = 0) {
      return this.#view.getUint32(at, true)
    }
    writeUInt32LE(value, at = 0) {
      this.#view.setUint32(at, value, true)
      return at + 4
    }
    toString(encoding = 'utf8') {
      if (encoding === 'utf8' || encoding === 'utf-8') return host.decode(this)
      if (encoding === 'hex')
        return Array.from(this, (byte) =>
          byte.toString(16).padStart(2, '0'),
        ).join('')
      const text = Array.from(this, (byte) => String.fromCharCode(byte)).join(
        '',
      )
      if (encoding === 'base64') return btoa(text)
      if (encoding === 'base64url')
        return btoa(text)
          .replaceAll('+', '-')
          .replaceAll('/', '_')
          .replace(/=+$/, '')
      return text
    }
    toJSON() {
      return { type: 'Buffer', data: Array.from(this) }
    }
  }

  const shown = (value) => {
    if (typeof value === 'string') return value
    if (value instanceof Error)
      return value.stack ? `${value}\n${value.stack}` : `${value}`
    try {
      return JSON.stringify(value) ?? String(value)
    } catch {
      return String(value)
    }
  }
  const print =
    (level) =>
    (...values) =>
      host.log(level, 'Script', values.map(shown).join(' '))

  define({
    setTimeout: (callback, delay, ...values) =>
      new Timeout(guarded(callback, values), delay, false),
    setInterval: (callback, delay, ...values) =>
      new Timeout(guarded(callback, values), delay, true),
    setImmediate: (callback, ...values) =>
      new Timeout(guarded(callback, values), 1, false),
    clearTimeout: stop,
    clearInterval: stop,
    clearImmediate: stop,
    TextEncoder,
    TextDecoder,
    URL,
    URLSearchParams,
    Buffer,
    console: {
      log: print('info'),
      info: print('info'),
      debug: print('debug'),
      warn: print('warn'),
      error: print('error'),
    },
  })

  define({
    __call: async (path, values) => {
      const steps = path.split('.')
      const name = steps.pop()
      const owner = steps.reduce((found, step) => found[step], globalThis)
      const result = await owner[name](...JSON.parse(values))
      return JSON.stringify(result === undefined ? null : result)
    },
  })
})()
