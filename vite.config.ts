import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import path from 'path'
import { readFileSync } from 'node:fs'
import { sentryVitePlugin } from '@sentry/vite-plugin'
import { build } from 'esbuild'

function mermaidFrame(): Plugin {
  const fileName = 'mermaid-frame.js'
  let bundle: Promise<Uint8Array> | undefined
  const source = () =>
    (bundle ??= build({
      entryPoints: [path.resolve(import.meta.dirname, 'src/features/clipboard/mermaidFrame.ts')],
      bundle: true,
      format: 'iife',
      minify: true,
      legalComments: 'inline',
      banner: {
        js: `/*! ${readFileSync(new URL('./node_modules/khroma/license', import.meta.url), 'utf8')} */`,
      },
      write: false,
    }).then(result => result.outputFiles[0].contents))

  return {
    name: 'clipsx-mermaid-frame',
    configureServer(server) {
      server.middlewares.use('/' + fileName, (_request, response, next) => {
        void source().then(contents => {
          response.setHeader('Content-Type', 'application/javascript')
          response.end(contents)
        }, next)
      })
    },
    async generateBundle() {
      this.emitFile({ type: 'asset', fileName, source: await source() })
    },
  }
}

// https://vitejs.dev/config/
const sentryPlugin =
  process.env.SENTRY_AUTH_TOKEN && process.env.SENTRY_RELEASE
    ? sentryVitePlugin({
        authToken: process.env.SENTRY_AUTH_TOKEN,
        org: 'infiniti-next',
        project: 'clipsx-desktop',
        release: { name: process.env.SENTRY_RELEASE, finalize: false },
        sourcemaps: { filesToDeleteAfterUpload: ['./dist/**/*.map'] },
        telemetry: false,
      })
    : null

export default defineConfig({
  plugins: [react(), mermaidFrame(), sentryPlugin].filter(Boolean),
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
    watch: {
      ignored: ['**/src-tauri/**'],
    },
  },
  resolve: {
    alias: {
      '@': path.resolve(import.meta.dirname, './src'),
    },
  },
  build: {
    target: 'esnext',
    sourcemap: true,
    rollupOptions: {
      input:
        process.env['CLIPSX_RECALL_RUNTIME_PROBE'] === '1'
          ? {
              app: path.resolve(import.meta.dirname, 'index.html'),
              recallGate: path.resolve(import.meta.dirname, 'recall-runtime-gate.html'),
              recallAcceptance: path.resolve(import.meta.dirname, 'recall-acceptance-gate.html'),
            }
          : undefined,
      output: {
        manualChunks(id) {
          if (id.includes('/node_modules/react/') || id.includes('/node_modules/react-dom/'))
            return 'react'
          if (id.includes('/node_modules/@tauri-apps/api/')) return 'tauri'
        },
      },
    },
  },
  // Signing credentials use TAURI_* and must never enter the client environment.
  envPrefix: 'VITE_',
})
