import { useCallback, useEffect, useMemo, useState } from 'react'
import { Alert, Button, Input, Popconfirm, Switch, Tag, Tooltip } from 'antd'
import {
  ClearOutlined, DeleteOutlined, PlusOutlined, ReloadOutlined,
  SafetyOutlined, SaveOutlined, UndoOutlined,
} from '@ant-design/icons'
import { clearAutoMitmBypass, fetchMitmBypass, putMitmBypass } from './api'
import type { AutoTrippedSnapshot, BypassRule, BypassRuleSpec, MitmBypassConfig } from './types'

/**
 * 123 号：TLS MITM 免解密绕过（mitm-bypass.json）与运行态握手拒签自动熔断回执。
 * 物理隔离于 runtime-config.json，修改不会惊动 macOS SystemExtension。
 * 自动熔断仅写内存并在 mitm-bypass.applied.json 暴露快照，不自动改写用户的静态 rules。
 */

function asDetailed(spec: BypassRuleSpec): BypassRule {
  return typeof spec === 'string'
    ? { host: spec, enabled: true }
    : { ...spec, enabled: spec.enabled ?? true }
}

function normalizeHost(host: string): string {
  const trimmed = host.trim()
  const unbracketed = trimmed.startsWith('[') && trimmed.endsWith(']')
    ? trimmed.slice(1, -1)
    : trimmed
  return unbracketed.replace(/\.+$/, '').toLowerCase()
}

function splitHostAndPort(raw: string): { host: string; port?: number } {
  const s = raw.trim()
  if (s.startsWith('[')) {
    const end = s.indexOf(']')
    if (end !== -1) {
      const host = s.slice(1, end)
      const tail = s.slice(end + 1)
      if (tail.startsWith(':')) {
        const p = Number(tail.slice(1))
        if (Number.isInteger(p)) return { host, port: p }
      }
      return { host }
    }
  }
  const colons = s.split(':').length - 1
  if (colons === 1) {
    const idx = s.lastIndexOf(':')
    const p = Number(s.slice(idx + 1))
    if (Number.isInteger(p)) return { host: s.slice(0, idx), port: p }
  }
  return { host: s }
}

function escapeRegex(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
}

function hostPatternMatches(pattern: string, targetHost: string): boolean {
  const pat = normalizeHost(pattern)
  const host = normalizeHost(targetHost)
  if (!pat) return false
  if (pat === '*') return true
  const globToFrag = (v: string) => v.split('*').map(escapeRegex).join('.+')
  let reStr: string
  if (pat.startsWith('*.')) {
    reStr = `^(?:.+\\.)+${globToFrag(pat.slice(2))}$`
  } else if (pat.startsWith('.')) {
    reStr = `^(?:.+\\.)?${globToFrag(pat.slice(1))}$`
  } else {
    reStr = `^${globToFrag(pat)}$`
  }
  try {
    return new RegExp(reStr).test(host)
  } catch {
    return false
  }
}

function isCoveredByStatic(item: AutoTrippedSnapshot, rules: BypassRuleSpec[]): boolean {
  const itemProc = item.process.trim().toLowerCase()
  return rules.some((spec) => {
    const r = asDetailed(spec)
    if (!r.enabled) return false
    const procSub = r.process?.trim().toLowerCase() ?? ''
    if (procSub && !itemProc.includes(procSub)) return false
    const { host } = splitHostAndPort(r.host)
    return hostPatternMatches(host, item.host)
  })
}

function sameRule(a: BypassRuleSpec, b: BypassRuleSpec): boolean {
  const ra = asDetailed(a)
  const rb = asDetailed(b)
  return (
    normalizeHost(ra.host) === normalizeHost(rb.host)
    && (ra.process?.trim().toLowerCase() ?? '') === (rb.process?.trim().toLowerCase() ?? '')
    && (ra.port ?? null) === (rb.port ?? null)
  )
}

function shortProcessLabel(proc: string): string {
  const clean = proc.trim().replace(/\/+$/, '')
  if (!clean) return ''
  const appMatch = clean.match(/\/([^/]+)\.app\/contents\/macos\/([^/]+)$/i)
  if (appMatch) {
    const app = appMatch[1]
    const bin = appMatch[2]
    return app.toLowerCase() === bin.toLowerCase() ? app : `${app} · ${bin}`
  }
  const idx = clean.lastIndexOf('/')
  return idx >= 0 ? clean.slice(idx + 1) : clean
}

function formatRemaining(expiresAtMs: number): string {
  const remSec = Math.max(0, Math.ceil((expiresAtMs - Date.now()) / 1000))
  if (remSec === 0) return '已到期'
  if (remSec < 60) return `剩 ${remSec}s`
  const min = Math.floor(remSec / 60)
  const sec = remSec % 60
  return sec === 0 ? `剩 ${min}m` : `剩 ${min}m${sec}s`
}

function formatTime(tsMs: number): string {
  try {
    return new Date(tsMs).toLocaleTimeString('zh-CN', { hour12: false })
  } catch {
    return ''
  }
}

export function MitmBypassSettingsCard() {
  const [saved, setSaved] = useState<MitmBypassConfig | null>(null)
  const [appliedVersion, setAppliedVersion] = useState<number | null>(null)
  const [appliedAt, setAppliedAt] = useState<number | null>(null)
  const [autoTripped, setAutoTripped] = useState<AutoTrippedSnapshot[]>([])
  const [draftAuto, setDraftAuto] = useState(true)
  const [draftRules, setDraftRules] = useState<BypassRuleSpec[]>([])
  const [newHost, setNewHost] = useState('')
  const [newProcess, setNewProcess] = useState('')
  const [newPort, setNewPort] = useState('')
  const [json, setJson] = useState('')
  const [showJson, setShowJson] = useState(false)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<{ kind: 'ok' | 'err' | 'wait'; text: string } | null>(null)

  const refreshReceiptOnly = useCallback(async () => {
    try {
      const resp = await fetchMitmBypass()
      setAppliedVersion(resp.applied?.version ?? null)
      setAppliedAt(resp.applied?.applied_at ?? null)
      setAutoTripped(resp.applied?.auto_tripped ?? [])
    } catch {
      // 后台轮询静默忽略瞬时失败，避免冲掉用户提示
    }
  }, [])

  const load = useCallback(async () => {
    try {
      const resp = await fetchMitmBypass()
      setSaved(resp.saved)
      setAppliedVersion(resp.applied?.version ?? null)
      setAppliedAt(resp.applied?.applied_at ?? null)
      setAutoTripped(resp.applied?.auto_tripped ?? [])
      setDraftAuto(resp.saved?.auto_bypass ?? true)
      setDraftRules(resp.saved?.rules ?? [])
      setShowJson(false)
    } catch {
      setMessage({ kind: 'err', text: '读取 TLS 绕过配置失败——请确认本地 Inspector 服务（serve）已启动。' })
    }
  }, [])

  useEffect(() => {
    void load()
    const timer = window.setInterval(() => { void refreshReceiptOnly() }, 5000)
    return () => window.clearInterval(timer)
  }, [load, refreshReceiptOnly])

  const baselineAuto = saved?.auto_bypass ?? true
  const baselineRules = saved?.rules ?? []
  const dirty = draftAuto !== baselineAuto || JSON.stringify(draftRules) !== JSON.stringify(baselineRules)
  const applied = appliedVersion !== null && saved !== null && appliedVersion >= saved.version && !dirty

  // 已进入（启用中的）静态规则的条目不再在「当前自动熔断」中重复展示
  const visibleAutoTripped = useMemo(
    () => autoTripped.filter((item) => !isCoveredByStatic(item, draftRules)),
    [autoTripped, draftRules],
  )
  const hiddenCount = autoTripped.length - visibleAutoTripped.length

  const addRule = () => {
    const host = newHost.trim()
    if (!host) return
    const proc = newProcess.trim()
    const portText = newPort.trim()
    let port: number | undefined
    if (portText) {
      const parsed = Number(portText)
      if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
        setMessage({ kind: 'err', text: '端口必须是 1–65535 的整数。' })
        return
      }
      port = parsed
    }
    const spec: BypassRuleSpec = proc || port !== undefined
      ? {
          host,
          ...(proc ? { process: proc } : {}),
          ...(port !== undefined ? { port } : {}),
          enabled: true,
        }
      : host
    if (draftRules.some((r) => sameRule(r, spec))) {
      setMessage({ kind: 'err', text: '已存在相同的绕过规则。' })
      return
    }
    setDraftRules((prev) => [...prev, spec])
    setNewHost('')
    setNewProcess('')
    setNewPort('')
    setMessage(null)
  }

  const toggleRule = (idx: number, enabled: boolean) => {
    setDraftRules((prev) => prev.map((spec, i) => (
      i === idx ? { ...asDetailed(spec), enabled } : spec
    )))
    setMessage(null)
  }

  const removeRule = (idx: number) => {
    setDraftRules((prev) => prev.filter((_, i) => i !== idx))
    setMessage(null)
  }

  const promoteToStatic = (item: AutoTrippedSnapshot) => {
    const spec: BypassRuleSpec = item.process
      ? { host: item.host, process: item.process, enabled: true, note: '由自动熔断转入' }
      : item.host
    if (draftRules.some((r) => sameRule(r, spec))) {
      setMessage({ kind: 'ok', text: `${item.host} 已在静态绕过列表里。` })
      return
    }
    setDraftRules((prev) => [...prev, spec])
    setMessage({ kind: 'wait', text: `已将 ${item.host} 移入静态待保存列表——点击「保存并应用」后永久生效。` })
  }

  const save = async () => {
    setBusy(true)
    const r = await putMitmBypass({
      version: saved?.version ?? 0,
      auto_bypass: draftAuto,
      rules: draftRules,
    })
    setBusy(false)
    if (!r.ok) {
      setMessage({ kind: 'err', text: `保存失败：${r.error ?? '未知错误'}（编辑内容已保留）` })
      return
    }
    await load()
    setMessage({ kind: 'wait', text: '已保存——等待宿主应用（约 2 秒）…' })
    window.setTimeout(() => { void refreshReceiptOnly() }, 2500)
  }

  const clearAuto = async () => {
    setBusy(true)
    const r = await clearAutoMitmBypass()
    setBusy(false)
    setMessage(r.ok
      ? { kind: 'wait', text: '已请求清空自动熔断表——宿主 ≤2 秒内生效…' }
      : { kind: 'err', text: `清空失败：${r.error}` })
    if (r.ok) window.setTimeout(() => { void refreshReceiptOnly() }, 2500)
  }

  const applyJson = () => {
    try {
      const parsed = JSON.parse(json) as Partial<MitmBypassConfig>
      if (!Array.isArray(parsed.rules)) throw new Error('缺 rules 数组')
      setDraftRules(parsed.rules)
      if (typeof parsed.auto_bypass === 'boolean') setDraftAuto(parsed.auto_bypass)
      setMessage(null)
    } catch (e) {
      setMessage({ kind: 'err', text: `JSON 不合法：${e instanceof Error ? e.message : String(e)}` })
    }
  }

  const dumpJson = () => JSON.stringify({ auto_bypass: draftAuto, rules: draftRules }, null, 2)

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><SafetyOutlined /> TLS 免解密绕过（mitm-bypass.json）</span>
        <span className="cc-meta">读完 ClientHello 后匹配 SNI / 进程；命中走盲隧道原样透传，不惊动系统扩展</span>
      </header>
      <div className="settings-body">
        {message && (
          <Alert
            className="drill-banner"
            type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'}
            showIcon
            title={message.text}
          />
        )}

        <div className="settings-row">
          <span className="settings-label">证书拒签自动熔断旁路（推荐开启；不修改静态规则）</span>
          <Switch size="small" checked={draftAuto} onChange={(v) => { setDraftAuto(v); setMessage(null) }} />
          {applied && <span className="cc-meta">已生效 v{appliedVersion}</span>}
          {appliedVersion === null && <span className="cc-meta">宿主尚未回执</span>}
        </div>

        <div className="bypass-subgroup">
          <div className="bypass-subhead">
            <span className="settings-label">静态绕过规则（{draftRules.length} 条）</span>
          </div>
          {draftRules.map((spec, i) => {
            const r = asDetailed(spec)
            const key = `${r.host}-${r.process ?? ''}-${r.port ?? ''}-${i}`
            return (
              <div key={key} className="bypass-item">
                <div className="bypass-item-main">
                  <Tooltip title={r.enabled ? '停用后恢复 MITM 解密' : '启用免解密透传'}>
                    <Switch size="small" checked={r.enabled} onChange={(v) => toggleRule(i, v)} />
                  </Tooltip>
                  <code className="bypass-host mono">{r.host}</code>
                  {r.process && (
                    <Tooltip title={r.process}>
                      <Tag variant="filled" color="blue" className="bypass-proc-tag">
                        {shortProcessLabel(r.process)}
                      </Tag>
                    </Tooltip>
                  )}
                  {r.port !== undefined && <Tag variant="filled" className="bypass-tag">:{r.port}</Tag>}
                  {r.note && <span className="cc-meta">{r.note}</span>}
                </div>
                <div className="bypass-item-side">
                  <Tooltip title="删除">
                    <Button size="small" danger icon={<DeleteOutlined />} onClick={() => removeRule(i)} />
                  </Tooltip>
                </div>
              </div>
            )
          })}
          {draftRules.length === 0 && (
            <p className="cc-hint">（空——仅在自动熔断触发或非 HTTP ALPN 时走盲隧道）</p>
          )}
          <div className="bypass-add-bar">
            <Input
              className="bypass-add-host"
              placeholder="域名模式，如 *.tgalileo.com 或 .icloud.com"
              value={newHost}
              onChange={(e) => setNewHost(e.target.value)}
              onPressEnter={addRule}
            />
            <Input
              className="bypass-add-proc"
              placeholder="进程限定（可选）"
              value={newProcess}
              onChange={(e) => setNewProcess(e.target.value)}
              onPressEnter={addRule}
            />
            <Input
              className="bypass-add-port"
              placeholder="端口"
              value={newPort}
              onChange={(e) => setNewPort(e.target.value)}
              onPressEnter={addRule}
            />
            <Button icon={<PlusOutlined />} onClick={addRule}>添加</Button>
          </div>
        </div>

        <div className="bypass-subgroup">
          <div className="bypass-subhead">
            <span className="settings-label">
              当前自动熔断（{visibleAutoTripped.length} 项）
            </span>
            {hiddenCount > 0 && <span className="cc-meta">已归入静态 {hiddenCount} 项</span>}
            {appliedAt !== null && <span className="cc-meta">回执 {formatTime(appliedAt)}</span>}
            <div className="bypass-subhead-actions">
              <Button size="small" icon={<ReloadOutlined />} onClick={() => void refreshReceiptOnly()}>
                刷新
              </Button>
              <Popconfirm title="清空所有运行态自动熔断条目？后续连接将重新尝试 MITM。" onConfirm={() => void clearAuto()}>
                <Button size="small" icon={<ClearOutlined />} disabled={autoTripped.length === 0 && appliedVersion === null}>
                  清空自动熔断
                </Button>
              </Popconfirm>
            </div>
          </div>
          {visibleAutoTripped.length === 0 ? (
            <p className="cc-hint">
              {hiddenCount > 0 ? '当前自动熔断条目均已加入静态绕过规则。' : '当前没有处于熔断窗口的主机。'}
            </p>
          ) : (
            visibleAutoTripped.map((item) => (
              <div key={`${item.process}-${item.host}-${item.ch_fp}`} className="bypass-auto-card">
                <div className="bypass-auto-top">
                  <div className="bypass-item-main">
                    <Tag variant="filled" color={item.state === 'open' ? 'orange' : 'gold'} className="bypass-tag">
                      {item.state === 'open' ? '熔断中' : '半开探测'}
                    </Tag>
                    <code className="bypass-host mono">{item.host}</code>
                    {item.process && (
                      <Tooltip title={item.process}>
                        <Tag variant="filled" color="blue" className="bypass-proc-tag">
                          {shortProcessLabel(item.process)}
                        </Tag>
                      </Tooltip>
                    )}
                  </div>
                  <div className="bypass-item-side">
                    <Button size="small" onClick={() => promoteToStatic(item)}>加入静态</Button>
                  </div>
                </div>
                <div className="bypass-auto-meta">
                  <Tooltip title={`ClientHello 结构指纹：${item.ch_fp}`}>
                    <code className="mono">fp:{item.ch_fp.slice(0, 8)}</code>
                  </Tooltip>
                  <span>放行 {item.bypassed_flows} 次</span>
                  <span>熔断 {item.trips} 轮</span>
                  <span>{formatRemaining(item.expires_at_ms)}</span>
                  <Tooltip title={item.reason}>
                    <span className="bypass-auto-reason">{item.reason}</span>
                  </Tooltip>
                </div>
              </div>
            ))
          )}
        </div>

        <div className="bypass-subgroup">
          <div className="bypass-subhead">
            <span className="settings-label">编辑 JSON 源码（mitm-bypass.json）</span>
            <Button size="small" onClick={() => { setJson(dumpJson()); setShowJson(!showJson) }}>
              {showJson ? '收起' : '展开'}
            </Button>
          </div>
          {showJson && (
            <>
              <Input.TextArea className="mono" rows={8} value={json} onChange={(e) => setJson(e.target.value)} />
              <div className="settings-actions">
                <Button size="small" onClick={applyJson}>应用到上表</Button>
                <Button size="small" onClick={() => setJson(dumpJson())}>还原编辑</Button>
              </div>
            </>
          )}
          <p className="cc-hint">
            支持精确域名（<code>example.com</code>）、子域通配（<code>*.tgalileo.com</code>）、含根域通配（<code>.icloud.com</code>）和多段通配（<code>*.cos.*.myqcloud.com</code>）。
            绕过连接不会产出明文 HTTP 观测事件。
          </p>
        </div>

        <div className="settings-actions">
          <Button
            type="primary"
            icon={<SaveOutlined />}
            loading={busy}
            disabled={!dirty}
            onClick={() => void save()}
          >
            保存并应用
          </Button>
          <Button
            icon={<UndoOutlined />}
            disabled={!dirty}
            onClick={() => { setDraftAuto(baselineAuto); setDraftRules(baselineRules); setMessage(null) }}
          >
            撤销修改
          </Button>
          {dirty && <span className="cc-meta">有未保存的修改</span>}
        </div>
      </div>
    </section>
  )
}
