# Plugins

Plugins are JavaScript or TypeScript modules that run inside RustLink. They can add routes, sources and filters, and change what players do. You don't need Node.js, but native Node.js modules don't work.

!!! warning

    A plugin can do anything the server can. Only install ones you trust.

## Write one

1. In the folder you start RustLink from, create `plugins/hello/index.ts`:

    ```ts
    export default function (server, config, context) {
      if (context.type !== 'master') return

      server.registerRoute('GET', '/v4/hello', (server, request, response, send) => {
        send(request, response, { hello: config.name ?? 'world' }, 200)
      })
    }
    ```

2. Add it to your [`config.ts`](configuration.md#configts):

    ```ts
    plugins: [{ name: 'hello', source: 'local' }],
    pluginConfig: { hello: { name: 'RustLink' } }
    ```

3. Restart RustLink and call it. Plugin routes need the password too:

    ```sh
    curl -H "Authorization: change-me" http://localhost:2333/v4/hello
    ```

    ```json
    {"hello":"RustLink"}
    ```

If you write `index.js` instead, put a `package.json` with `"type": "module"` next to it. Without it, `export` isn't understood.

`GET /v4/info` lists the plugins that loaded. If yours is missing, the log says why.

## Use one from npm

Install it with `npm install` in the folder you start RustLink from, then name the package:

```ts
plugins: [{ name: 'my-plugin', source: 'npm', package: 'rustlink-my-plugin' }]
```

## How a plugin runs

RustLink calls your default function with three values:

| Value | What it is |
| --- | --- |
| `server` | The methods below, and the server's settings, sessions and sources |
| `config` | Your part of `pluginConfig` |
| `context` | `{ type, workerId, pluginName, meta }` |

It calls the function once for each part of the server, so check `context.type`:

| `context.type` | Part | Methods |
| --- | --- | --- |
| `master` | HTTP and websocket | `registerRoute`, `registerMiddleware`, `registerTrackModifier`, `registerWebSocketInterceptor`, `registerPlayerInterceptor` |
| `voice-worker` | Players and sound | `registerSource`, `registerFilter`, `registerAudioInterceptor`, `registerWorkerInterceptor` |
| `source-worker`, `micro-worker` | Searches | none |

With `cluster.enabled` set to `false`, the second part is called `worker`.
