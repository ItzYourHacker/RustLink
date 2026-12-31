globalThis.prover = (() => {
  const LIMIT_MS = 3000
  const output = []
  let mint

  const reply = (snapshot) =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error('VM operation timed out')),
        LIMIT_MS,
      )
      const finish = (response) => {
        clearTimeout(timer)
        resolve(response)
      }
      snapshot(finish, [undefined, undefined, output, undefined])
    })

  return {
    async open({ page, settings, interpreter, program, name }) {
      const { window } = new NativeDOM(page)
      const { document, location, origin, navigator } = window
      Object.assign(globalThis, { window, document, location, origin })
      if (!('navigator' in globalThis)) {
        Object.defineProperty(globalThis, 'navigator', {
          value: navigator,
          configurable: true,
        })
      }
      if (settings) {
        const yt = { config_: settings }
        globalThis.yt = yt
        window.yt = yt
      }
      new Function(interpreter)()
      const vm = globalThis[name]
      if (!vm) throw new Error('VM not found')
      if (!vm.a) throw new Error('VM init function not found')
      const started = Promise.withResolvers()
      try {
        await vm.a(
          program,
          (snapshot) => started.resolve(snapshot),
          true,
          undefined,
          () => {},
          [[], []],
        )
      } catch (error) {
        throw new Error(`Could not load program: ${error?.message ?? error}`)
      }
      const snapshot = await started.promise
      if (!snapshot) throw new Error('Asynchronous snapshot function not found')
      const response = await reply(snapshot)
      if (typeof output[0] !== 'function') throw new Error('PMD:Undefined')
      return response
    },
    async trust(token) {
      const [getMinter] = output
      mint = await getMinter(new Uint8Array(Buffer.from(token, 'base64')))
      if (typeof mint !== 'function') throw new Error('APF:Failed')
    },
    async mint(identifier) {
      const result = await mint(new TextEncoder().encode(identifier))
      if (!result) throw new Error('YNJ:Undefined')
      if (!(result instanceof Uint8Array)) throw new Error('ODM:Invalid')
      return Buffer.from(result).toString('base64url')
    },
  }
})()
