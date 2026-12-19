import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// 读面走 inspector serve（127.0.0.1:8642）——dev 代理避免 CORS
export default defineConfig({
  plugins: [react()],
  server: {
    port: 5174,
    strictPort: true,
    proxy: {
      '/api': { target: 'http://127.0.0.1:8642', changeOrigin: true },
    },
  },
})
