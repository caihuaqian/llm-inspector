import { useCallback, useEffect, useState } from 'react'
import { Alert, Button, Input, Popconfirm, Switch, Tag, Tooltip } from 'antd'
import {
  ArrowDownOutlined, ArrowUpOutlined, DeleteOutlined, PartitionOutlined,
  PlusOutlined, ReloadOutlined, SaveOutlined, UndoOutlined,
} from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import i18n from './i18n'
import { fetchRoutes, putRoutes, reloadDialect, resetRoutes } from './api'
import type { AppliedDialect, RouteRule, RouteTarget, RoutesConfig } from './types'

/**
 * 107 号：协议分流路由（routes.json）——哪个 URL 归哪个协议、哪个 JS 方言，只由这张表决定。
 * 自上而下、首条命中为准。路由上的 enabled 是路由与方言**唯一**的启停开关。
 * 保存走文件通道，宿主 watcher ≤2 秒应用并写回执；版本追上才标「已生效」。
 */

const PROTOCOL: Record<string, { name: string; color: string }> = {
  'anthropic-messages': { name: 'Anthropic', color: 'orange' },
  'openai-responses': { name: 'Responses', color: 'green' },
  'openai-chat': { name: 'Chat', color: 'geekblue' },
  gemini: { name: 'Gemini', color: 'blue' },
}


function asList(t: RouteTarget): string[] {
  return Array.isArray(t) ? t : [t]
}

function targetView(t: RouteTarget): { text: string; color: string; dialect: string | null } {
  const [first, ...rest] = asList(t)
  if (first === 'ignore') return { text: i18n.t('routes.targetIgnore'), color: 'default', dialect: null }
  if (first === 'auto') return { text: i18n.t('routes.targetAuto'), color: 'purple', dialect: null }
  if (first.startsWith('dialect:')) {
    const id = first.slice('dialect:'.length)
    return { text: i18n.t('routes.targetDialect', { id }), color: 'gold', dialect: id }
  }
  const names = [first, ...rest].map((p) => PROTOCOL[p]?.name ?? p)
  return { text: names.join(' / '), color: PROTOCOL[first]?.color ?? 'default', dialect: null }
}

/** 匹配条件的紧凑写法：方法 · 主机 · 路径条件 */
function matchText(r: RouteRule): string {
  const m = r.match
  const parts: string[] = []
  parts.push(m.methods?.length ? m.methods.join(' ').toUpperCase() : i18n.t('common.requestMethodAny'))
  parts.push(m.hosts?.length ? m.hosts.join(', ') : i18n.t('common.hostAny'))
  if (m.path) parts.push(i18n.t('common.pathEq', { value: m.path }))
  if (m.path_prefix) parts.push(i18n.t('common.pathPrefix', { value: m.path_prefix }))
  if (m.path_suffix?.length) parts.push(i18n.t('common.pathSuffix', { value: m.path_suffix.join(' / ') }))
  if (m.path_contains?.length) parts.push(i18n.t('common.pathContains', { value: m.path_contains.join(' / ') }))
  return parts.join(' · ')
}

function DialectStatus({ d, onReload }: { d: AppliedDialect | undefined; onReload: () => void }) {
  const { t } = useTranslation()
  if (!d) return <Tooltip title={t('routes.statusMissingTip')}><Tag variant="filled" color="red">{t('dialects.statusMissing')}</Tag></Tooltip>
  if (d.error) return <Tooltip title={d.error}><Tag variant="filled" color="red">{t('dialects.statusLoadFailed')}</Tag></Tooltip>
  if (d.loaded) {
    return (
      <>
        <Tag variant="filled" color="green">{t('dialects.statusLoaded')}</Tag>
        <Tooltip title={t('routes.reloadJsTip')}>
          <Button size="small" icon={<ReloadOutlined />} onClick={onReload}>{t('routes.reloadJs')}</Button>
        </Tooltip>
      </>
    )
  }
  return <Tag variant="filled">{t('routes.statusUnloaded')}</Tag>
}

export function RoutesSettingsCard({
  refreshKey = 0,
  onRoutesChanged,
}: {
  refreshKey?: number
  onRoutesChanged?: () => void
}) {
  const { t } = useTranslation()
  const [saved, setSaved] = useState<RoutesConfig | null>(null)
  const [appliedVersion, setAppliedVersion] = useState<number | null>(null)
  const [dialects, setDialects] = useState<AppliedDialect[]>([])
  const [draft, setDraft] = useState<RouteRule[]>([])
  const [json, setJson] = useState('')
  const [showJson, setShowJson] = useState(false)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<{ kind: 'ok' | 'err' | 'wait'; text: string } | null>(null)

  const load = useCallback(async () => {
    try {
      const resp = await fetchRoutes()
      setSaved(resp.saved)
      setAppliedVersion(resp.applied?.version ?? null)
      setDialects(resp.applied?.dialects ?? [])
      if (resp.saved) setDraft(resp.saved.routes)
      setShowJson(false)
    } catch {
      setMessage({ kind: 'err', text: t('routes.loadError') })
    }
  }, [t])

  useEffect(() => { void load() }, [load, refreshKey])

  const dirty = JSON.stringify(draft) !== JSON.stringify(saved?.routes ?? [])
  const applied = appliedVersion !== null && saved !== null && appliedVersion >= saved.version && !dirty
  const dialectOf = (id: string) => dialects.find((d) => d.id === id)
  const unbound = dialects.filter((d) => d.bound_routes.length === 0)

  const update = (fn: (prev: RouteRule[]) => RouteRule[]) => { setDraft((prev) => fn(prev)); setMessage(null) }
  const move = (i: number, dir: -1 | 1) => update((prev) => {
    const j = i + dir
    if (j < 0 || j >= prev.length) return prev
    const next = [...prev]
    ;[next[i], next[j]] = [next[j], next[i]]
    return next
  })
  const toggle = (i: number, enabled: boolean) =>
    update((prev) => prev.map((r, k) => (k === i ? { ...r, enabled } : r)))
  const remove = (i: number) => update((prev) => prev.filter((_, k) => k !== i))
  /** 给还没绑定路由的脚本加一条：只填目标，匹配条件去 JSON 里补 */
  const addFor = (id: string) => {
    update((prev) => [...prev, { id: `${id}-route`, enabled: true, match: {}, target: `dialect:${id}` }])
    setShowJson(true)
  }

  const save = async () => {
    if (!saved) return
    setBusy(true)
    const r = await putRoutes({ ...saved, routes: draft })
    setBusy(false)
    if (!r.ok) {
      setMessage({ kind: 'err', text: t('common.saveFailedKeepDraft', { error: r.error ?? t('common.unknownError') }) })
      return
    }
    await load()
    onRoutesChanged?.()
    setMessage({ kind: 'wait', text: t('common.savedWaitingHost') })
    window.setTimeout(() => { void load(); onRoutesChanged?.() }, 2500)
  }

  const applyJson = () => {
    try {
      const parsed = JSON.parse(json) as { routes?: RouteRule[] }
      if (!Array.isArray(parsed.routes)) throw new Error(t('routes.jsonMissingRoutes'))
      update(() => parsed.routes!)
      setMessage(null)
    } catch (e) {
      setMessage({ kind: 'err', text: t('common.jsonInvalid', { error: e instanceof Error ? e.message : String(e) }) })
    }
  }

  const reset = async () => {
    setBusy(true)
    const r = await resetRoutes()
    setBusy(false)
    setMessage(r.ok ? { kind: 'ok', text: t('routes.resetOk') } : { kind: 'err', text: t('routes.resetFailed', { error: r.error ?? t('common.unknownError') }) })
    if (r.ok) { await load(); onRoutesChanged?.() }
  }

  const doReload = async (id: string) => {
    const r = await reloadDialect(id)
    setMessage(r.ok
      ? { kind: 'wait', text: t('routes.reloadWaiting', { id }) }
      : { kind: 'err', text: t('routes.reloadFailed', { error: r.error ?? t('common.unknownError') }) })
    if (r.ok) window.setTimeout(() => { void load() }, 2500)
  }

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><PartitionOutlined /> {t('routes.title')}</span>
        <span className="cc-meta">{t('routes.meta')}</span>
      </header>
      <div className="settings-body">
        {message && <Alert className="drill-banner" type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'} showIcon title={message.text} />}
        {appliedVersion === null && <p className="cc-hint">{t('common.hostNoReceiptHint')}</p>}
        {applied && <p className="cc-meta">{t('common.appliedVersion', { version: appliedVersion })}</p>}
        {unbound.length > 0 && (
          <p className="cc-hint">
            {t('routes.unboundFound')}
            {unbound.map((d) => (
              <span key={d.id} style={{ marginRight: 12 }}>
                <code className="mono">{d.id}.js</code>{' '}
                <Button size="small" icon={<PlusOutlined />} onClick={() => addFor(d.id)}>{t('routes.addRoute')}</Button>
              </span>
            ))}
          </p>
        )}
        <div className="rule-list">
          {draft.map((r, i) => {
            const tv = targetView(r.target)
            return (
              <div key={r.id} className="rule-row">
                <span className="cc-meta">{i + 1}</span>
                <Tooltip title={r.enabled ? t('routes.disableTip') : t('routes.enableTip')}>
                  <Switch size="small" checked={r.enabled} onChange={(v) => toggle(i, v)} />
                </Tooltip>
                <Tag variant="filled" color={tv.color}>{tv.text}</Tag>
                <Tooltip title={r.id}>
                  <code className="rule-value mono">{matchText(r)}</code>
                </Tooltip>
                {r.note && <span className="cc-meta">{r.note}</span>}
                {tv.dialect && <DialectStatus d={dialectOf(tv.dialect)} onReload={() => void doReload(tv.dialect!)} />}
                <Tooltip title={t('routes.moveUpTip')}><Button size="small" icon={<ArrowUpOutlined />} disabled={i === 0} onClick={() => move(i, -1)} /></Tooltip>
                <Tooltip title={t('routes.moveDownTip')}><Button size="small" icon={<ArrowDownOutlined />} disabled={i === draft.length - 1} onClick={() => move(i, 1)} /></Tooltip>
                <Tooltip title={t('common.delete')}><Button size="small" danger icon={<DeleteOutlined />} onClick={() => remove(i)} /></Tooltip>
              </div>
            )
          })}
          {draft.length === 0 && <p className="cc-hint">{t('routes.emptyRules')}</p>}
        </div>
        <div className="settings-row">
          <span className="settings-label">{t('routes.jsonLabel')}</span>
          <Button size="small" onClick={() => { setJson(JSON.stringify({ routes: draft }, null, 2)); setShowJson(!showJson) }}>
            {showJson ? t('common.collapse') : t('common.expand')}
          </Button>
        </div>
        {showJson && (
          <>
            <Input.TextArea className="mono" rows={12} value={json} onChange={(e) => setJson(e.target.value)} />
            <div className="settings-actions">
              <Button size="small" onClick={applyJson}>{t('common.applyToTable')}</Button>
              <Button size="small" onClick={() => setJson(JSON.stringify({ routes: draft }, null, 2))}>{t('common.restoreDraft')}</Button>
            </div>
          </>
        )}
        <p className="cc-hint">
          {t('routes.targetHintPrefix')}<code>ignore</code> / <code>auto</code> / <code>dialect:&lt;id&gt;</code> / <code>anthropic-messages</code> · <code>openai-responses</code> · <code>openai-chat</code> · <code>gemini</code>{t('routes.targetHintEnd')}
        </p>
        <div className="settings-actions">
          <Button type="primary" icon={<SaveOutlined />} loading={busy} disabled={!dirty || !saved} onClick={() => void save()}>{t('common.saveAndApply')}</Button>
          <Button icon={<UndoOutlined />} disabled={!dirty} onClick={() => { setDraft(saved?.routes ?? []); setMessage(null) }}>{t('common.revertChanges')}</Button>
          <Popconfirm title={t('routes.resetConfirm')} onConfirm={() => void reset()}>
            <Button icon={<ReloadOutlined />}>{t('routes.resetBtn')}</Button>
          </Popconfirm>
          {dirty && <span className="cc-meta">{t('common.unsavedChanges')}</span>}
        </div>
      </div>
    </section>
  )
}
