import type { ReactNode } from 'react'
import {
  AppstoreOutlined, BarChartOutlined, DatabaseOutlined, DesktopOutlined, SettingOutlined,
  InboxOutlined, ThunderboltOutlined, UploadOutlined, DownloadOutlined,
} from '@ant-design/icons'
import { fmtTokens } from './display'

export type WorkspaceView = 'calls' | 'dash' | 'settings'

export function Sidebar({ view, onChange }: {
  view: WorkspaceView; onChange: (view: WorkspaceView) => void
}) {
  return (
    <aside className="sidebar">
      <a className="brand" href="#" onClick={(e) => { e.preventDefault(); onChange('calls') }} aria-label="LLM Inspector 首页">
        <img src="/logo-primary.png" alt="" className="brand-icon" />
        <span><strong>LLM Inspector</strong><small>每一次调用，清晰可见</small></span>
      </a>
      <div className="nav-section-label">工作空间</div>
      <nav className="navigation" aria-label="主导航">
        <button className={view === 'calls' ? 'nav-item active' : 'nav-item'}
          aria-label="调用记录"
          aria-current={view === 'calls' ? 'page' : undefined} onClick={() => onChange('calls')}>
          <AppstoreOutlined /><span>调用记录</span>
        </button>
        <button className={view === 'dash' ? 'nav-item active' : 'nav-item'}
          aria-label="用量统计"
          aria-current={view === 'dash' ? 'page' : undefined} onClick={() => onChange('dash')}>
          <BarChartOutlined /><span>用量统计</span>
        </button>
        <button className={view === 'settings' ? 'nav-item active' : 'nav-item'}
          aria-label="运行设置"
          aria-current={view === 'settings' ? 'page' : undefined} onClick={() => onChange('settings')}>
          <SettingOutlined /><span>运行设置</span>
        </button>
      </nav>
      <div className="sidebar-bottom">
        <div className="workspace-note"><DatabaseOutlined /><div><strong>数据留在本机</strong><p>本地记录 · 随时查看</p></div></div>
        <div className="workspace-id"><DesktopOutlined /><span>本地工作空间</span><span className="local-label">LOCAL</span></div>
      </div>
    </aside>
  )
}

export function ConnectionStatus({ live }: { live: boolean }) {
  return <span className={`connection-status ${live ? 'connected' : ''}`} role="status">
    <span className="connection-dot" />{live ? '实时连接' : '连接已断开'}
  </span>
}

function Metric({ title, value, note, icon, accent, unit }: {
  title: string; value: number; note: string; icon: ReactNode; accent?: boolean; unit?: string
}) {
  const u = unit ?? (title === 'LLM 调用' ? '次' : 'tokens')
  return <article className={`metric ${accent ? 'metric-accent' : ''}`}>
    <div className="metric-heading"><span>{title}</span><span className="metric-icon">{icon}</span></div>
    <div className="metric-value" title={value.toLocaleString()}>{unit === '%' ? value.toFixed(1) : fmtTokens(value)}<span>{u}</span></div>
    <div className="metric-note">{note}</div>
  </article>
}

export function Metrics({ totals }: { totals: { calls: number; inTok: number; outTok: number; cache: number } }) {
  const totalIn = totals.inTok + totals.cache
  const hit = totalIn > 0 ? (totals.cache / totalIn) * 100 : 0
  return <section className="metrics" aria-label="所选范围 LLM 用量">
    <Metric title="LLM 调用" value={totals.calls} note="所选范围内的调用次数" icon={<ThunderboltOutlined />} accent />
    <Metric title="输入用量" value={totalIn} note="含缓存读取与新读（上下文总量）" icon={<UploadOutlined />} />
    <Metric title="输出用量" value={totals.outTok} note="模型生成的内容" icon={<DownloadOutlined />} />
    <Metric title="缓存命中" value={hit} unit="%" note={`缓存读取 ${fmtTokens(totals.cache)} / 输入总量 ${fmtTokens(totalIn)}`} icon={<InboxOutlined />} />
  </section>
}
