import { useCallback, useEffect, useMemo, useState } from 'react'
import { Alert, Button, Input, Popconfirm, Switch, Tag, Tooltip } from 'antd'
import {
  ClearOutlined, DeleteOutlined, PlusOutlined, ReloadOutlined,
  SafetyOutlined, SaveOutlined, UndoOutlined,
} from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import i18n from './i18n'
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
  if (remSec === 0) return i18n.t('bypass.remainingExpired')
  if (remSec < 60) return i18n.t('bypass.remainingSec', { s: remSec })
  const min = Math.floor(remSec / 60)
  const sec = remSec % 60
  return sec === 0 ? i18n.t('bypass.remainingMin', { m: min }) : i18n.t('bypass.remainingMinSec', { m: min, s: sec })
}

function formatTime(tsMs: number): string {
  try {
    return new Date(tsMs).toLocaleTimeString(i18n.resolvedLanguage ?? 'zh-CN', { hour12: false })
  } catch {
    return ''
  }
}

export function MitmBypassSettingsCard() {
  const { t } = useTranslation()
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
      setMessage({ kind: 'err', text: t('bypass.loadError') })
    }
  }, [t])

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
        setMessage({ kind: 'err', text: t('bypass.invalidPort') })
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
      setMessage({ kind: 'err', text: t('bypass.dupRule') })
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
      ? { host: item.host, process: item.process, enabled: true, note: t('bypass.promotedNote') }
      : item.host
    if (draftRules.some((r) => sameRule(r, spec))) {
      setMessage({ kind: 'ok', text: t('bypass.alreadyStatic', { host: item.host }) })
      return
    }
    setDraftRules((prev) => [...prev, spec])
    setMessage({ kind: 'wait', text: t('bypass.movedToStatic', { host: item.host }) })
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
      setMessage({ kind: 'err', text: t('common.saveFailedKeepDraft', { error: r.error ?? t('common.unknownError') }) })
      return
    }
    await load()
    setMessage({ kind: 'wait', text: t('common.savedWaitingHost') })
    window.setTimeout(() => { void refreshReceiptOnly() }, 2500)
  }

  const clearAuto = async () => {
    setBusy(true)
    const r = await clearAutoMitmBypass()
    setBusy(false)
    setMessage(r.ok
      ? { kind: 'wait', text: t('bypass.clearWaiting') }
      : { kind: 'err', text: t('bypass.clearFailed', { error: r.error ?? t('common.unknownError') }) })
    if (r.ok) window.setTimeout(() => { void refreshReceiptOnly() }, 2500)
  }

  const applyJson = () => {
    try {
      const parsed = JSON.parse(json) as Partial<MitmBypassConfig>
      if (!Array.isArray(parsed.rules)) throw new Error(t('bypass.jsonMissingRules'))
      setDraftRules(parsed.rules)
      if (typeof parsed.auto_bypass === 'boolean') setDraftAuto(parsed.auto_bypass)
      setMessage(null)
    } catch (e) {
      setMessage({ kind: 'err', text: t('common.jsonInvalid', { error: e instanceof Error ? e.message : String(e) }) })
    }
  }

  const dumpJson = () => JSON.stringify({ auto_bypass: draftAuto, rules: draftRules }, null, 2)

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><SafetyOutlined /> {t('bypass.title')}</span>
        <span className="cc-meta">{t('bypass.meta')}</span>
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
          <span className="settings-label">{t('bypass.autoLabel')}</span>
          <Switch size="small" checked={draftAuto} onChange={(v) => { setDraftAuto(v); setMessage(null) }} />
          {applied && <span className="cc-meta">{t('common.appliedVersion', { version: appliedVersion })}</span>}
          {appliedVersion === null && <span className="cc-meta">{t('common.hostNoReceipt')}</span>}
        </div>

        <div className="bypass-subgroup">
          <div className="bypass-subhead">
            <span className="settings-label">{t('bypass.staticHead', { count: draftRules.length })}</span>
          </div>
          {draftRules.map((spec, i) => {
            const r = asDetailed(spec)
            const key = `${r.host}-${r.process ?? ''}-${r.port ?? ''}-${i}`
            return (
              <div key={key} className="bypass-item">
                <div className="bypass-item-main">
                  <Tooltip title={r.enabled ? t('bypass.ruleDisableTip') : t('bypass.ruleEnableTip')}>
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
                  <Tooltip title={t('common.delete')}>
                    <Button size="small" danger icon={<DeleteOutlined />} onClick={() => removeRule(i)} />
                  </Tooltip>
                </div>
              </div>
            )
          })}
          {draftRules.length === 0 && (
            <p className="cc-hint">{t('bypass.rulesEmpty')}</p>
          )}
          <div className="bypass-add-bar">
            <Input
              className="bypass-add-host"
              placeholder={t('bypass.hostPlaceholder')}
              value={newHost}
              onChange={(e) => setNewHost(e.target.value)}
              onPressEnter={addRule}
            />
            <Input
              className="bypass-add-proc"
              placeholder={t('bypass.procPlaceholder')}
              value={newProcess}
              onChange={(e) => setNewProcess(e.target.value)}
              onPressEnter={addRule}
            />
            <Input
              className="bypass-add-port"
              placeholder={t('bypass.portPlaceholder')}
              value={newPort}
              onChange={(e) => setNewPort(e.target.value)}
              onPressEnter={addRule}
            />
            <Button icon={<PlusOutlined />} onClick={addRule}>{t('common.add')}</Button>
          </div>
        </div>

        <div className="bypass-subgroup">
          <div className="bypass-subhead">
            <span className="settings-label">
              {t('bypass.autoHead', { count: visibleAutoTripped.length })}
            </span>
            {hiddenCount > 0 && <span className="cc-meta">{t('bypass.hiddenStatic', { count: hiddenCount })}</span>}
            {appliedAt !== null && <span className="cc-meta">{t('bypass.receiptTime', { time: formatTime(appliedAt) })}</span>}
            <div className="bypass-subhead-actions">
              <Button size="small" icon={<ReloadOutlined />} onClick={() => void refreshReceiptOnly()}>
                {t('common.refresh')}
              </Button>
              <Popconfirm title={t('bypass.clearConfirm')} onConfirm={() => void clearAuto()}>
                <Button size="small" icon={<ClearOutlined />} disabled={autoTripped.length === 0 && appliedVersion === null}>
                  {t('bypass.clearBtn')}
                </Button>
              </Popconfirm>
            </div>
          </div>
          {visibleAutoTripped.length === 0 ? (
            <p className="cc-hint">
              {hiddenCount > 0 ? t('bypass.autoAllStatic') : t('bypass.autoEmpty')}
            </p>
          ) : (
            visibleAutoTripped.map((item) => (
              <div key={`${item.process}-${item.host}-${item.ch_fp}`} className="bypass-auto-card">
                <div className="bypass-auto-top">
                  <div className="bypass-item-main">
                    <Tag variant="filled" color={item.state === 'open' ? 'orange' : 'gold'} className="bypass-tag">
                      {item.state === 'open' ? t('bypass.stateOpen') : t('bypass.stateHalfOpen')}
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
                    <Button size="small" onClick={() => promoteToStatic(item)}>{t('bypass.addToStatic')}</Button>
                  </div>
                </div>
                <div className="bypass-auto-meta">
                  <Tooltip title={`ClientHello fingerprint: ${item.ch_fp}`}>
                    <code className="mono">fp:{item.ch_fp.slice(0, 8)}</code>
                  </Tooltip>
                  <span>{t('bypass.bypassedFlows', { count: item.bypassed_flows })}</span>
                  <span>{t('bypass.trips', { count: item.trips })}</span>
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
            <span className="settings-label">{t('bypass.jsonLabel')}</span>
            <Button size="small" onClick={() => { setJson(dumpJson()); setShowJson(!showJson) }}>
              {showJson ? t('common.collapse') : t('common.expand')}
            </Button>
          </div>
          {showJson && (
            <>
              <Input.TextArea className="mono" rows={8} value={json} onChange={(e) => setJson(e.target.value)} />
              <div className="settings-actions">
                <Button size="small" onClick={applyJson}>{t('common.applyToTable')}</Button>
                <Button size="small" onClick={() => setJson(dumpJson())}>{t('common.restoreDraft')}</Button>
              </div>
            </>
          )}
          <p className="cc-hint">
            {t('bypass.hintPrefix')}<code>example.com</code>{t('bypass.hintMid1')}<code>*.tgalileo.com</code>{t('bypass.hintMid2')}<code>.icloud.com</code>{t('bypass.hintMid3')}<code>*.cos.*.myqcloud.com</code>{t('bypass.hintEnd')}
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
            {t('common.saveAndApply')}
          </Button>
          <Button
            icon={<UndoOutlined />}
            disabled={!dirty}
            onClick={() => { setDraftAuto(baselineAuto); setDraftRules(baselineRules); setMessage(null) }}
          >
            {t('common.revertChanges')}
          </Button>
          {dirty && <span className="cc-meta">{t('common.unsavedChanges')}</span>}
        </div>
      </div>
    </section>
  )
}
