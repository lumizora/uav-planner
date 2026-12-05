import vue from '@vitejs/plugin-vue'
import { defineConfig, loadEnv, normalizePath } from 'vite'
import { viteStaticCopy } from 'vite-plugin-static-copy'
import { fileURLToPath } from 'node:url'

export default defineConfig(({ mode }) => {
  const origin = process.env.UAV_API_ORIGIN || loadEnv(mode, process.cwd(), 'UAV_').UAV_API_ORIGIN || 'http://127.0.0.1:8080'
  const proxy = { '^/(?:v1/|healthz$|readyz$|docs(?:/|$))': origin }
  return {
    define: { CESIUM_BASE_URL: JSON.stringify('/cesium-assets/') },
    plugins: [
      vue(),
      viteStaticCopy({
        targets: ['Workers', 'ThirdParty', 'Assets', 'Widgets'].map((folder) => ({
          src: normalizePath(fileURLToPath(new URL(`./node_modules/cesium/Build/Cesium/${folder}`, import.meta.url))),
          dest: 'cesium-assets',
          rename: { stripBase: 4 },
        })),
      }),
    ],
    server: { host: '127.0.0.1', proxy },
    preview: { host: '127.0.0.1', proxy },
  }
})
