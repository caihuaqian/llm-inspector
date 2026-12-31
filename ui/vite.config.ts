import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// 读面走 inspector serve（127.0.0.1:8642）——dev 代理避免 CORS；base: './' 兼容任意子路径静态挂载
export default defineConfig({
  base: './',
  plugins: [react()],
  server: {
    port: 5174,
    strictPort: true,
    proxy: {
      '/api': { target: 'http://127.0.0.1:8642', changeOrigin: true },
    },
  },
})
