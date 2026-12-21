import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Alert, Button, Input, Segmented, Spin, Switch, Tag, Tooltip } from 'antd'
import { AimOutlined, AppstoreOutlined, DeleteOutlined, SaveOutlined, UndoOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import { fetchRuntimeConfig, putRuntimeConfig } from './api'
import { CaTrustSettingsCard } from './CaTrustSettingsCard'
import { DialectPluginsCard } from './DialectPluginsCard'
import { MitmBypassSettingsCard } from './MitmBypassSettingsCard'
import { RoutesSettingsCard } from './RoutesSettingsCard'
import type { FilterRule, FilterSpec, RuntimeConfig, RuleMode } from './types'

/**
 * 48 / 107 号：运行设置（#settings）——监听目标 / 协议分流路由 / 未识别流量记录。
 * 区分「已保存」与「已生效」：保存写文件通道，扩展进程 watcher ≤2s 应用并写
 * applied.json 回执；版本追上才标「已生效」，失联/未运行如实展示。
 * 生效边界（工单 §三）：监听规则只影响之后的新连接；策略在事件边界应用。
 * JS 方言的启停、重载并进了「协议分流路由」卡片（107 号）——开关就是路由上的 enabled。
 */

const PRESETS = ['codex', 'claude', 'agy']
// Windows 桌面端与 agy.exe 分开匹配，避免选中其他软件的 language_server.exe。
const AGY_WINDOWS_PATH = String.raw`(?i)\\Programs\\antigravity\\(Antigravity|resources\\bin\\language_server)\.exe$`

// 89 号：Linux 预设走 path 尾锚/目录成分正则——claude 的宽式同时覆盖
// npm 布局（claude.exe）与自更新版本目录（share/claude/versions/x.y.z）。
// 严禁放裸 +python/+node 预设（会误抓全机脚本）
const LINUX_PRESETS: { label: string; value: string }[] = [
  { label: '+claude', value: '/claude(/|\\.exe$|$)' },
  { label: '+codex', value: '/codex$' },
  { label: '+at', value: '/at$' },
]

const MODE_LABEL_KEY: Record<RuleMode, 'settings.modeName' | 'settings.modePath' | 'settings.modeCmdline' | 'settings.modePid'> = {
  name: 'settings.modeName', path: 'settings.modePath', cmdline: 'settings.modeCmdline', pid: 'settings.modePid',
}

/** 旧字符串规则 → 展示用结构（值 = path 子串语义） */
function asRule(spec: FilterSpec): FilterRule {
  return typeof spec === 'string' ? { mode: 'path', value: spec } : spec
}

type UnknownMode = 'sample' | 'full' | 'off'

const UNKNOWN_DESC_KEY: Record<UnknownMode, 'settings.unknownSampleDesc' | 'settings.unknownFullDesc' | 'settings.unknownOffDesc'> = {
  sample: 'settings.unknownSampleDesc',
  full: 'settings.unknownFullDesc',
  off: 'settings.unknownOffDesc',
}

export function SettingsView() {
  const { t, i18n } = useTranslation()
  const [saved, setSaved] = useState<RuntimeConfig | null>(null)
  const [appliedVersion, setAppliedVersion] = useState<number | null>(null)
  const [appliedAt, setAppliedAt] = useState<number | null>(null)
  const [loading, setLoading] = useState(true)
  const [loadError, setLoadError] = useState('')
  const [dirty, setDirty] = useState(false)
  const [saving, setSaving] = useState(false)
  const [applying, setApplying] = useState(false)
  const [message, setMessage] = useState<{ kind: 'ok' | 'err' | 'wait'; text: string } | null>(null)

  // 编辑态（保存前只改本地）
  const [rules, setRules] = useState<FilterSpec[]>([])
  const [unknown, setUnknown] = useState<UnknownMode>('sample')
  const [recordHost, setRecordHost] = useState('')
  const [redact, setRedact] = useState(false)
  const [newRule, setNewRule] = useState('')
  const [newMode, setNewMode] = useState<RuleMode>('name')
  // 89 号：按捕获后端平台因地制宜（老 serve 不报告 platform → 按 mac 呈现）
  const [platform, setPlatform] = useState('macos')
  const [routesRefreshKey, setRoutesRefreshKey] = useState(0)
  const isLinux = platform === 'linux'
  const backendWord = platform === 'macos' ? t('settings.backendMacos') : t('settings.backendLinux')
  const timeFmt = (ts: number) => new Date(ts).toLocaleTimeString(i18n.resolvedLanguage ?? 'zh-CN', { hour12: false })
  const pollTimer = useRef<number | null>(null)

  const load = useCallback(async () => {
    setLoading(true)
    setLoadError('')
    try {
      const resp = await fetchRuntimeConfig()
      setPlatform(resp.platform ?? 'macos')
      setSaved(resp.saved)
      setAppliedVersion(resp.applied ? resp.applied.version : null)
      setAppliedAt(resp.applied ? resp.applied.applied_at : null)
      if (resp.saved) {
        setRules(resp.saved.filters)
        setUnknown((resp.saved.unknown as UnknownMode) ?? 'sample')
        setRecordHost(resp.saved.record_host ?? '')
        setRedact(!!resp.saved.redact)
        setDirty(false)
      }
    } catch {
      setLoadError(t('settings.loadError'))
    } finally {
      setLoading(false)
    }
  }, [t])

  useEffect(() => { void load(); return () => { if (pollTimer.current) window.clearInterval(pollTimer.current) } }, [load])

  // 保存 → 轮询 applied 直到版本追上（≤12s）
  const save = useCallback(async () => {
    if (!saved && !dirty) return // 首存场景（无存量配置）也允许：version 由服务端 +1
    // 89 号：Linux 仅收 path/cmdline——存量 name/pid 规则先迁移/删除（服务端 PUT 同样 400 兜底）
    if (isLinux) {
      const bad = rules.some((r) => {
        const m = asRule(r).mode
        return m === 'name' || m === 'pid'
      })
      if (bad) {
        setMessage({ kind: 'err', text: t('settings.linuxModeError') })
        return
      }
    }
    setSaving(true)
    setMessage(null)
    const cfg: RuntimeConfig = {
      version: saved?.version ?? 0,
      filters: rules,
      unknown,
      redact,
      record_host: recordHost.trim(),
    }
    const r = await putRuntimeConfig(cfg)
    setSaving(false)
    if (!r.ok) {
      setMessage({ kind: 'err', text: t('common.saveFailedKeepDraft', { error: r.error ?? t('common.unknownError') }) })
      return
    }
    setDirty(false)
    setMessage({ kind: 'wait', text: t('settings.savedWaiting', { backend: backendWord }) })
    setApplying(true)
    const deadline = Date.now() + 12_000
    if (pollTimer.current) window.clearInterval(pollTimer.current)
    pollTimer.current = window.setInterval(async () => {
      try {
        const resp = await fetchRuntimeConfig()
        const ver = resp.saved?.version ?? 0
        setSaved(resp.saved)
        if (resp.applied) {
          setAppliedVersion(resp.applied.version)
          setAppliedAt(resp.applied.applied_at)
        }
        if ((resp.applied?.version ?? -1) >= ver || Date.now() > deadline) {
          window.clearInterval(pollTimer.current!)
          pollTimer.current = null
          setApplying(false)
          if ((resp.applied?.version ?? -1) >= ver) {
            setMessage({ kind: 'ok', text: t('settings.appliedMsg', { version: ver, time: timeFmt(resp.applied!.applied_at) }) })
          } else {
            setMessage({ kind: 'err', text: t('settings.appliedTimeout', { backend: backendWord }) })
          }
        }
      } catch { /* 轮询闪断：等下一轮 */ }
    }, 1500)
  }, [saved, rules, unknown, redact, recordHost, dirty, isLinux, backendWord, t, i18n.resolvedLanguage])

  const revert = useCallback(() => { void load(); setMessage(null) }, [load])

  const addRules = (...items: FilterRule[]) => {
    setRules((prev) => [...prev, ...items])
    setNewRule('')
    setDirty(true)
  }
  const addManualRule = () => {
    const value = newRule.trim()
    if (value) addRules({ mode: newMode, value, exclude: false })
  }
  const missingPresetRules = (name: string) => {
    const items: FilterRule[] = [{ mode: 'name', value: name, exclude: false }]
    if (platform === 'windows' && name === 'agy') {
      items.push({ mode: 'path', value: AGY_WINDOWS_PATH, exclude: false })
    }
    // 已有的排除规则也算已配置，避免追加同一条包含规则覆盖用户选择。
    return items.filter((item) => !rules.some((rule) => {
      if (typeof rule === 'string' || rule.mode !== item.mode) return false
      if (platform === 'windows' && rule.mode === 'name') {
        return rule.value.toLowerCase().replace(/\.exe$/, '') === item.value
      }
      return rule.value === item.value
    }))
  }
  const toggleExclude = (i: number) => {
    setRules((prev) => prev.map((r, j) => (j === i ? { ...asRule(r), exclude: !asRule(r).exclude } : r)))
    setDirty(true)
  }
  const removeRule = (i: number) => {
    setRules((prev) => prev.filter((_, j) => j !== i))
    setDirty(true)
  }
  /** 89 号：存量 name 规则 → 等价 path 精确式 `/(v|v\.exe)$`（正则元字符按字面量转义） */
  const migrateName = (i: number) => {
    setRules((prev) => prev.map((r, j) => {
      if (j !== i) return r
      const rule = asRule(r)
      if (rule.mode !== 'name') return r
      const esc = rule.value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
      return { mode: 'path' as const, value: `/(${esc}|${esc}\\.exe)$`, exclude: rule.exclude }
    }))
    setDirty(true)
  }

  // Linux 上新增规则的默认模式 = path（89 §4.2；'name' 只可能是初始值）
  useEffect(() => { if (isLinux && newMode === 'name') setNewMode('path') }, [isLinux, newMode])

  const appliedMatch = appliedVersion !== null && saved !== null && appliedVersion >= saved.version && !dirty

  const statusLine = useMemo(() => {
    if (loadError) return <Alert type="warning" showIcon title={loadError} />
    if (appliedVersion === null) {
      return <Alert type="info" showIcon title={t('settings.statusNoReceipt', { backend: backendWord })} />
    }
    return appliedMatch
      ? <Alert type="success" showIcon title={<span>{t('settings.statusApplied', { version: appliedVersion })}{appliedAt ? ` · ${timeFmt(appliedAt)}` : ''}</span>} />
      : <Alert type="warning" showIcon title={t('settings.statusMismatch', { saved: saved?.version ?? '?', applied: appliedVersion })} />
  }, [appliedVersion, appliedAt, appliedMatch, saved, loadError, backendWord, t, i18n.resolvedLanguage])

  if (loading) return <div className="dash-empty center"><Spin /></div>

  return (
    <div className="settings">
      <div className="settings-head">
        <span className="cc-meta">{t('settings.headNote', { backend: backendWord })}</span>
      </div>
      {statusLine}
      {message && <Alert type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'} showIcon title={message.text} />}

      <CaTrustSettingsCard />

      <section className="cc-section">
        <header className="cc-section-head">
          <span className="cc-section-toggle"><AimOutlined /> {t('settings.targetsTitle')}</span>
          <span className="cc-meta">{t('settings.targetsMeta')}</span>
        </header>
        <div className="settings-body">
          {isLinux
            ? <p className="cc-hint">
                <b>{t('settings.modePath')}</b>{t('settings.targetsLinuxHintPrefix')}<code>/proc/&lt;pid&gt;/exe</code>{t('settings.targetsLinuxHintMid')}<code>/at$</code>, <code>^/opt/agent/</code>);
                {' '}<b>{t('settings.modeCmdline')}</b>{t('settings.targetsLinuxHintCmd')}<code>agent/run\.py</code>{t('settings.targetsEmptyTail')}
              </p>
            : <p className="cc-hint">
                <b>{t('settings.modeName')}</b>{t('settings.targetsMacHintName')}<code>at</code>{t('settings.targetsMacHintNameEnd')}
                <b>{t('settings.modePath')}</b>{t('settings.targetsMacHintPath')}<code>artifacttrace</code> / <code>^/Applications/Slack</code>{t('settings.targetsMacHintPathEnd')}
                <b>{t('settings.modePid')}</b>{t('settings.targetsMacHintPid')}
              </p>}
          <div className="rule-list">
            {rules.map((r, i) => {
              const rule = asRule(r)
              const legacy = typeof r === 'string'
              // 89 号：Linux 上 name/pid 为存量旧模式——name 可一键迁移，pid 提示删除
              const stale = isLinux && (rule.mode === 'name' || rule.mode === 'pid')
              return (
                <div key={i} className="rule-row">
                  <Tooltip title={stale ? t('settings.staleLinuxTip') : undefined}>
                    <Tag variant="filled" color={stale ? 'red' : rule.exclude ? 'red' : 'blue'}>{t(MODE_LABEL_KEY[rule.mode])}{legacy || stale ? t('settings.legacySuffix') : ''}</Tag>
                  </Tooltip>
                  <code className="rule-value mono">{rule.value}</code>
                  {isLinux && rule.mode === 'name' && (
                    <Tooltip title={t('settings.migrateTip', { value: rule.value })}>
                      <Button size="small" onClick={() => migrateName(i)}>{t('settings.migrate')}</Button>
                    </Tooltip>
                  )}
                  <Tooltip title={rule.exclude ? t('settings.includeTip') : t('settings.excludeTip')}><Button size="small" onClick={() => toggleExclude(i)}>{rule.exclude ? t('settings.include') : t('settings.exclude')}</Button></Tooltip>
                  <Tooltip title={t('common.delete')}><Button size="small" danger icon={<DeleteOutlined />} onClick={() => removeRule(i)} /></Tooltip>
                </div>
              )
            })}
            {rules.length === 0 && <p className="cc-hint">{t('settings.rulesEmpty')}</p>}
          </div>
          <div className="rule-add">
            <Segmented value={newMode} onChange={(v) => setNewMode(v as RuleMode)}
              options={isLinux
                ? [{ label: t('settings.modePath'), value: 'path' }, { label: t('settings.modeCmdline'), value: 'cmdline' }]
                : [{ label: t('settings.modeName'), value: 'name' }, { label: t('settings.modePath'), value: 'path' }, { label: t('settings.modePid'), value: 'pid' }]} />
            <Input className="rule-input" placeholder={isLinux
              ? (newMode === 'cmdline' ? t('settings.placeholderCmdline') : t('settings.placeholderLinuxPath'))
              : (newMode === 'name' ? t('settings.placeholderName') : newMode === 'path' ? t('settings.placeholderMacPath') : t('settings.placeholderPid'))}
              value={newRule} onChange={(e) => setNewRule(e.target.value)}
              onPressEnter={addManualRule} />
            <Button onClick={addManualRule}>{t('common.add')}</Button>
            {isLinux
              ? LINUX_PRESETS.filter((p) => !rules.some((r) => asRule(r).mode === 'path' && asRule(r).value === p.value)).map((p) => (
                  <Button key={p.label} size="small" type="dashed" onClick={() => addRules({ mode: 'path', value: p.value, exclude: false })}>{p.label}</Button>
                ))
              : PRESETS.map((p) => {
                  const missing = missingPresetRules(p)
                  return missing.length > 0 && (
                    <Button key={p} size="small" type="dashed" onClick={() => addRules(...missing)}>+{p}</Button>
                  )
                })}
          </div>
        </div>
      </section>

      <DialectPluginsCard
        refreshKey={routesRefreshKey}
        onRoutesChanged={() => setRoutesRefreshKey((k) => k + 1)}
      />

      <RoutesSettingsCard
        refreshKey={routesRefreshKey}
        onRoutesChanged={() => setRoutesRefreshKey((k) => k + 1)}
      />

      <MitmBypassSettingsCard />

      <section className="cc-section">
        <header className="cc-section-head">
          <span className="cc-section-toggle"><AppstoreOutlined /> {t('settings.unknownTitle')}</span>
          <span className="cc-meta">{t('settings.unknownMeta')}</span>
        </header>
        <div className="settings-body">
          <Segmented value={unknown} onChange={(v) => { setUnknown(v as UnknownMode); setDirty(true) }}
            options={[
              { label: t('settings.unknownSampleOpt'), value: 'sample' },
              { label: t('settings.unknownFullOpt'), value: 'full' },
              { label: t('settings.unknownOffOpt'), value: 'off' },
            ]} />
          <p className="cc-hint">{t(UNKNOWN_DESC_KEY[unknown])}</p>
          <div className="settings-row">
            <span className="settings-label">{t('settings.recordHostLabel')}</span>
            <Input className="rule-input" placeholder={t('settings.recordHostPlaceholder')} value={recordHost}
              onChange={(e) => { setRecordHost(e.target.value); setDirty(true) }} disabled={unknown !== 'full'} />
          </div>
          <div className="settings-row">
            <span className="settings-label">{t('settings.redactLabel')}</span>
            <Switch size="small" checked={redact} onChange={(v) => { setRedact(v); setDirty(true) }} />
          </div>
          <p className="cc-hint">{t('settings.unknownFootnote')}</p>
        </div>
      </section>

      <div className="settings-actions">
        <Button type="primary" icon={<SaveOutlined />} loading={saving || applying} disabled={!dirty}
          onClick={() => void save()}>{t('common.saveAndApply')}</Button>
        <Button icon={<UndoOutlined />} disabled={!dirty} onClick={revert}>{t('common.revertChanges')}</Button>
        {dirty && <span className="cc-meta">{t('common.unsavedChanges')}</span>}
      </div>
    </div>
  )
}
