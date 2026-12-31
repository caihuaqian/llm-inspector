import { Segmented } from 'antd'
import {
  AppstoreOutlined, BarChartOutlined, DatabaseOutlined, DesktopOutlined, GlobalOutlined,
  NodeIndexOutlined, SettingOutlined,
} from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import { normalizeLocale, type AppLocale } from './i18n'
import { fmtTokens } from './display'

export type WorkspaceView = 'calls' | 'analytics' | 'dash' | 'settings' | 'flows'

export function Sidebar({ view, onChange }: {
  view: WorkspaceView; onChange: (view: WorkspaceView) => void
}) {
  const { t, i18n } = useTranslation()
  const locale = normalizeLocale(i18n.resolvedLanguage ?? i18n.language)
  return (
    <aside className="sidebar">
      <a className="brand" href="#" onClick={(e) => { e.preventDefault(); onChange('calls') }} aria-label={t('nav.brandHome')}>
        <img src="./logo-primary.png" alt="" className="brand-icon" />
        <span><strong>LLM Inspector</strong><small>{t('nav.brandTagline')}</small></span>
      </a>
      <div className="nav-section-label">{t('nav.workspace')}</div>
      <nav className="navigation" aria-label={t('nav.mainNav')}>
        <button className={view === 'calls' ? 'nav-item active' : 'nav-item'}
          aria-label={t('nav.calls')}
          aria-current={view === 'calls' ? 'page' : undefined} onClick={() => onChange('calls')}>
          <AppstoreOutlined /><span>{t('nav.calls')}</span>
        </button>
        <button className={view === 'analytics' ? 'nav-item active' : 'nav-item'}
          aria-label={t('nav.analytics')}
          aria-current={view === 'analytics' ? 'page' : undefined} onClick={() => onChange('analytics')}>
          <NodeIndexOutlined /><span>{t('nav.analytics')}</span>
        </button>
        <button className={view === 'dash' ? 'nav-item active' : 'nav-item'}
          aria-label={t('nav.stats')}
          aria-current={view === 'dash' ? 'page' : undefined} onClick={() => onChange('dash')}>
          <BarChartOutlined /><span>{t('nav.stats')}</span>
        </button>
        <button className={view === 'flows' ? 'nav-item active' : 'nav-item'}
          aria-current={view === 'flows' ? 'page' : undefined} onClick={() => onChange('flows')}>
          <span className="nav-icon">◎</span><span>{t('nav.flows')}</span>
        </button>
        <button className={view === 'settings' ? 'nav-item active' : 'nav-item'}
          aria-label={t('nav.settings')}
          aria-current={view === 'settings' ? 'page' : undefined} onClick={() => onChange('settings')}>
          <SettingOutlined /><span>{t('nav.settings')}</span>
        </button>
      </nav>
      <div className="sidebar-bottom">
        <div className="workspace-id" style={{ justifyContent: 'space-between', marginBottom: 8 }}>
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <GlobalOutlined /><span>{t('nav.language')}</span>
          </span>
          <Segmented
            size="small"
            aria-label={t('nav.language')}
            value={locale}
            onChange={(v) => { void i18n.changeLanguage(v as AppLocale) }}
            options={[
              { label: '中文', value: 'zh-CN' },
              { label: 'EN', value: 'en-US' },
            ]}
          />
        </div>
        <div className="workspace-note"><DatabaseOutlined /><div><strong>{t('nav.dataLocalTitle')}</strong><p>{t('nav.dataLocalDesc')}</p></div></div>
        <div className="workspace-id"><DesktopOutlined /><span>{t('nav.localWorkspace')}</span><span className="local-label">LOCAL</span></div>
      </div>
    </aside>
  )
}

export function ConnectionStatus({ live }: { live: boolean }) {
  const { t } = useTranslation()
  return <span className={`connection-status ${live ? 'connected' : ''}`} role="status">
    <span className="connection-dot" />{live ? t('nav.liveConnected') : t('nav.liveDisconnected')}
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
  const { t } = useTranslation()
  // 按逐行口径 hit_denom 计算总输入，避免把 OpenAI/Gemini 已含在 input_tokens 里的 cache_read 重复相加
  const totalIn = cacheHit ? cacheHit.denom : inputTokens + cacheRead
  const hit = cacheHit ?? (totalIn > 0 ? { num: cacheRead, denom: totalIn } : null)
  const hitPct = hit && hit.denom > 0 ? (hit.num / hit.denom) * 100 : null
  const note = cacheHitNote ?? (
    hit && hit.denom > 0
      ? t('cards.cacheHitNote', { num: fmtTokens(hit.num), denom: fmtTokens(hit.denom), mode: t('cards.modeRow') })
      : t('common.noData')
  )
  const cards: Array<[string, string, string?]> = [
    [t('cards.llmCalls'), fmtTokens(calls)],
    [t('cards.inputUsage'), fmtTokens(totalIn), t('cards.inputUsageNote')],
    [t('cards.outputUsage'), fmtTokens(outputTokens)],
    [t('cards.cacheHit'), hitPct === null ? t('common.none') : `${hitPct.toFixed(1)}%`, note],
  ]
  return (
    <section className="dash-cards" aria-label={t('cards.ariaLabel')}>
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
