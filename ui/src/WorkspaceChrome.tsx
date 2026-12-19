import {
  AppstoreOutlined, BarChartOutlined, DatabaseOutlined, DesktopOutlined, SettingOutlined,
} from '@ant-design/icons'
import { fmtTokens } from './display'

export type WorkspaceView = 'calls' | 'dash' | 'settings' | 'flows'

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
        <button className={view === 'flows' ? 'nav-item active' : 'nav-item'}
          aria-current={view === 'flows' ? 'page' : undefined} onClick={() => onChange('flows')}>
          <span className="nav-icon">◎</span><span>流观测</span>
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

export interface UsageCardsProps {
  calls: number
  inputTokens: number
  outputTokens: number
  cacheRead: number
  /** 逐行口径缓存命中率（与 #stats / 模型汇总一致） */
  cacheHit?: { num: number; denom: number } | null
  cacheHitNote?: string
}

/** #stats 与 #calls 复用的四联用量指标卡片（统一紧凑样式与口径） */
export function UsageCards({
  calls, inputTokens, outputTokens, cacheRead, cacheHit, cacheHitNote,
}: UsageCardsProps) {
  // 按逐行口径 hit_denom 计算总输入，避免把 OpenAI/Gemini 已含在 input_tokens 里的 cache_read 重复相加
  const totalIn = cacheHit ? cacheHit.denom : inputTokens + cacheRead
  const hit = cacheHit ?? (totalIn > 0 ? { num: cacheRead, denom: totalIn } : null)
  const hitPct = hit && hit.denom > 0 ? (hit.num / hit.denom) * 100 : null
  const note = cacheHitNote ?? (
    hit && hit.denom > 0
      ? `缓存读取 ${fmtTokens(hit.num)} / 输入分母 ${fmtTokens(hit.denom)}（逐行口径）`
      : '该范围无用量数据'
  )
  const cards: Array<[string, string, string?]> = [
    ['LLM 调用', fmtTokens(calls)],
    ['输入用量', fmtTokens(totalIn), '含缓存读取与非缓存输入（逐行口径）'],
    ['输出用量', fmtTokens(outputTokens)],
    ['缓存命中', hitPct === null ? '—' : `${hitPct.toFixed(1)}%`, note],
  ]
  return (
    <section className="dash-cards" aria-label="所选范围 LLM 用量">
      {cards.map(([label, v, sub]) => (
        <div key={label} className="dash-card">
          <span>{label}</span>
          <strong className="mono">{v}</strong>
          {sub ? <em className="dash-card-note">{sub}</em> : null}
        </div>
      ))}
    </section>
  )
}
