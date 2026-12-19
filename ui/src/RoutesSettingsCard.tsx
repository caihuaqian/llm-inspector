import { useCallback, useEffect, useState } from 'react'
import { Alert, Button, Input, Popconfirm, Switch, Tag, Tooltip } from 'antd'
import {
  ArrowDownOutlined, ArrowUpOutlined, DeleteOutlined, PartitionOutlined,
  PlusOutlined, ReloadOutlined, SaveOutlined, UndoOutlined,
} from '@ant-design/icons'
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
  if (first === 'ignore') return { text: '忽略', color: 'default', dialect: null }
  if (first === 'auto') return { text: '自动 · 按请求体', color: 'purple', dialect: null }
  if (first.startsWith('dialect:')) {
    const id = first.slice('dialect:'.length)
    return { text: `方言 ${id}`, color: 'gold', dialect: id }
  }
  const names = [first, ...rest].map((p) => PROTOCOL[p]?.name ?? p)
  return { text: names.join(' / '), color: PROTOCOL[first]?.color ?? 'default', dialect: null }
}

/** 匹配条件的紧凑写法：方法 · 主机 · 路径条件 */
function matchText(r: RouteRule): string {
  const m = r.match
  const parts: string[] = []
  parts.push(m.methods?.length ? m.methods.join(' ').toUpperCase() : '任意方法')
  parts.push(m.hosts?.length ? m.hosts.join(', ') : '任意域名')
  if (m.path) parts.push(`路径 = ${m.path}`)
  if (m.path_prefix) parts.push(`前缀 ${m.path_prefix}`)
  if (m.path_suffix?.length) parts.push(`结尾 ${m.path_suffix.join(' / ')}`)
  if (m.path_contains?.length) parts.push(`包含 ${m.path_contains.join(' / ')}`)
  return parts.join(' · ')
}

function DialectStatus({ d, onReload }: { d: AppliedDialect | undefined; onReload: () => void }) {
  if (!d) return <Tooltip title="dialects/ 目录里没有这个脚本"><Tag variant="filled" color="red">文件不存在</Tag></Tooltip>
  if (d.error) return <Tooltip title={d.error}><Tag variant="filled" color="red">装载失败</Tag></Tooltip>
  if (d.loaded) {
    return (
      <>
        <Tag variant="filled" color="green">已装载</Tag>
        <Tooltip title="换掉这个方言的引擎（源码没变也换）；在途会话按原版本收尾">
          <Button size="small" icon={<ReloadOutlined />} onClick={onReload}>重载 JS</Button>
        </Tooltip>
      </>
    )
  }
  return <Tag variant="filled">未装载</Tag>
}

export function RoutesSettingsCard({
  refreshKey = 0,
  onRoutesChanged,
}: {
  refreshKey?: number
  onRoutesChanged?: () => void
}) {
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
      setMessage({ kind: 'err', text: '读取路由表失败——请确认本地 Inspector 服务（serve）已启动。' })
    }
  }, [])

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
      setMessage({ kind: 'err', text: `保存失败：${r.error ?? '未知错误'}（编辑内容已保留）` })
      return
    }
    await load()
    onRoutesChanged?.()
    setMessage({ kind: 'wait', text: '已保存——等待宿主应用（约 2 秒）…' })
    window.setTimeout(() => { void load(); onRoutesChanged?.() }, 2500)
  }

  const applyJson = () => {
    try {
      const parsed = JSON.parse(json) as { routes?: RouteRule[] }
      if (!Array.isArray(parsed.routes)) throw new Error('缺 routes 数组')
      update(() => parsed.routes!)
      setMessage(null)
    } catch (e) {
      setMessage({ kind: 'err', text: `JSON 不合法：${e instanceof Error ? e.message : String(e)}` })
    }
  }

  const reset = async () => {
    setBusy(true)
    const r = await resetRoutes()
    setBusy(false)
    setMessage(r.ok ? { kind: 'ok', text: '已恢复默认规则' } : { kind: 'err', text: `恢复失败：${r.error}` })
    if (r.ok) { await load(); onRoutesChanged?.() }
  }

  const doReload = async (id: string) => {
    const r = await reloadDialect(id)
    setMessage(r.ok
      ? { kind: 'wait', text: `已请求重载 ${id}——在途会话按原版本收尾…` }
      : { kind: 'err', text: `重载请求失败：${r.error}` })
    if (r.ok) window.setTimeout(() => { void load() }, 2500)
  }

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><PartitionOutlined /> 协议分流路由（routes.json）</span>
        <span className="cc-meta">自上而下、首条命中为准；开关就是路由与方言的启停。改路由不惊动系统扩展</span>
      </header>
      <div className="settings-body">
        {message && <Alert className="drill-banner" type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'} showIcon title={message.text} />}
        {appliedVersion === null && <p className="cc-hint">宿主尚未回执（capture 未运行或刚启动）——这里保存的路由会在下次运行时应用。</p>}
        {applied && <p className="cc-meta">已生效 v{appliedVersion}</p>}
        {unbound.length > 0 && (
          <p className="cc-hint">
            发现尚未绑定路由的脚本：
            {unbound.map((d) => (
              <span key={d.id} style={{ marginRight: 12 }}>
                <code className="mono">{d.id}.js</code>{' '}
                <Button size="small" icon={<PlusOutlined />} onClick={() => addFor(d.id)}>添加路由</Button>
              </span>
            ))}
          </p>
        )}
        <div className="rule-list">
          {draft.map((r, i) => {
            const t = targetView(r.target)
            return (
              <div key={r.id} className="rule-row">
                <span className="cc-meta">{i + 1}</span>
                <Tooltip title={r.enabled ? '停用后这条规则不参与匹配；方言路由的引擎随之退休' : '启用'}>
                  <Switch size="small" checked={r.enabled} onChange={(v) => toggle(i, v)} />
                </Tooltip>
                <Tag variant="filled" color={t.color}>{t.text}</Tag>
                <Tooltip title={r.id}>
                  <code className="rule-value mono">{matchText(r)}</code>
                </Tooltip>
                {r.note && <span className="cc-meta">{r.note}</span>}
                {t.dialect && <DialectStatus d={dialectOf(t.dialect)} onReload={() => void doReload(t.dialect!)} />}
                <Tooltip title="上移（更先匹配）"><Button size="small" icon={<ArrowUpOutlined />} disabled={i === 0} onClick={() => move(i, -1)} /></Tooltip>
                <Tooltip title="下移"><Button size="small" icon={<ArrowDownOutlined />} disabled={i === draft.length - 1} onClick={() => move(i, 1)} /></Tooltip>
                <Tooltip title="删除"><Button size="small" danger icon={<DeleteOutlined />} onClick={() => remove(i)} /></Tooltip>
              </div>
            )
          })}
          {draft.length === 0 && <p className="cc-hint">（空——所有请求都不会被识别）</p>}
        </div>
        <div className="settings-row">
          <span className="settings-label">编辑 JSON 源码（增删规则、换反代域名、企业多态网关）</span>
          <Button size="small" onClick={() => { setJson(JSON.stringify({ routes: draft }, null, 2)); setShowJson(!showJson) }}>
            {showJson ? '收起' : '展开'}
          </Button>
        </div>
        {showJson && (
          <>
            <Input.TextArea className="mono" rows={12} value={json} onChange={(e) => setJson(e.target.value)} />
            <div className="settings-actions">
              <Button size="small" onClick={applyJson}>应用到上表</Button>
              <Button size="small" onClick={() => setJson(JSON.stringify({ routes: draft }, null, 2))}>还原编辑</Button>
            </div>
          </>
        )}
        <p className="cc-hint">
          目标可写：<code>ignore</code> / <code>auto</code> / <code>dialect:&lt;文件名&gt;</code> / <code>anthropic-messages</code> · <code>openai-responses</code> · <code>openai-chat</code> · <code>gemini</code>（或它们的数组）。
          自动档按请求体形状判协议；判出来的结果不会回写这张表。
        </p>
        <div className="settings-actions">
          <Button type="primary" icon={<SaveOutlined />} loading={busy} disabled={!dirty || !saved} onClick={() => void save()}>保存并应用</Button>
          <Button icon={<UndoOutlined />} disabled={!dirty} onClick={() => { setDraft(saved?.routes ?? []); setMessage(null) }}>撤销修改</Button>
          <Popconfirm title="恢复默认规则？你自己加的规则会被移除。" onConfirm={() => void reset()}>
            <Button icon={<ReloadOutlined />}>恢复默认规则</Button>
          </Popconfirm>
          {dirty && <span className="cc-meta">有未保存的修改</span>}
        </div>
      </div>
    </section>
  )
}
