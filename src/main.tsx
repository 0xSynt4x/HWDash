import './assets/main.css'

import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import App from './App'
import { installErrorCapture } from './utils/diagnostics'

// 🔴 先装错误捕获再渲染:面板 freeze 时后端日志看不到任何线索,
//   未捕获的异常以前只打在 DevTools 里(用户根本看不到),现在全部落盘。
installErrorCapture()

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <App />
  </StrictMode>
)
