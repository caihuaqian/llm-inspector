import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Alert, Button, Input, Segmented, Spin, Switch, Tag, Tooltip } from 'antd'
import {
  AimOutlined, AppstoreOutlined, CheckCircleOutlined, DeleteOutlined,
  ReloadOutlined, SaveOutlined, UndoOutlined,
} from '@ant-design/icons'
import { fetchRuntimeConfig, putRuntimeConfig, reloadPlugin } from './api'
import type { FilterRule, FilterSpec, PluginState, RuntimeConfig, RuleMode } from './types'

/**
 * 48 号：运行设置（#settings）——监听目标 / 自定义插件 / 未识别流量记录。
 * 区分「已保存」与「已生效」：保存写文件通道，扩展进程 watcher ≤2s 应用并写
 * applied.json 回执；版本追上才标「已生效」，失联/未运行如实展示。
 * 生效边界（工单 §三）：监听规则只影响之后的新连接；策略在事件边界应用；
 * 插件源未变复用引擎（在途会话不换 JS），重载则老引擎退休收尾。
 */

// 53 号：预设走 name 模式（basename 精确——这些进程名唯一；Edge 的 helper
// 名带后缀不适合 name 模式，故不在预设里）
const PRESETS = ['codex', 'claude', 'agy']

const MODE_LABEL: Record<RuleMode, string> = { name: '程序名', path: '路径正则', pid: 'PID' }

/** 旧字符串规则 → 展示用结构（值 = path 子串语义） */
function asRule(spec: FilterSpec): FilterRule {
  return typeof spec === 'string' ? { mode: 'path', value: spec } : spec
}

type UnknownMode = 'sample' | 'full' | 'off'

const UNKNOWN_DESC: Record<UnknownMode, string> = {
  sample: '日常采样：按类别/月配额保存请求响应样本（5 对/类）',
  full: '开发录制：完整成对样本（每 host/会话上限 20 对，仅滤静态资源）',
  off: '不记录：不新增样本；历史保留，网络转发不受影响',
}

export function SettingsView() {
  const [saved, setSaved] = useState<RuntimeConfig | null>(null)
  const [appliedVersion, setAppliedVersion] = useState<number | null>(null)
  const [appliedAt, setAppliedAt] = useState<number | null>(null)
  const [plugins, setPlugins] = useState<PluginState[]>([])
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
  const [pluginEnabled, setPluginEnabled] = useState<Record<string, boolean>>({})
  const [newRule, setNewRule] = useState('')
  const [newMode, setNewMode] = useState<RuleMode>('name')
  const pollTimer = useRef<number | null>(null)

  const load = useCallback(async () => {
    setLoading(true)
    setLoadError('')
    try {
      const resp = await fetchRuntimeConfig()
      setSaved(resp.saved)
      setAppliedVersion(resp.applied ? resp.applied.version : null)
      setAppliedAt(resp.applied ? resp.applied.applied_at : null)
      setPlugins(resp.applied?.plugins ?? [])
      if (resp.saved) {
        setRules(resp.saved.filters)
        setUnknown((resp.saved.unknown as UnknownMode) ?? 'sample')
        setRecordHost(resp.saved.record_host ?? '')
        setRedact(!!resp.saved.redact)
        setPluginEnabled(Object.fromEntries(resp.saved.plugins.map((p) => [p.id, p.enabled])))
        setDirty(false)
      }
    } catch {
      setLoadError('读取配置失败——请确认本地 Inspector 服务（serve）已启动。')
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => { void load(); return () => { if (pollTimer.current) window.clearInterval(pollTimer.current) } }, [load])

  // 保存 → 轮询 applied 直到版本追上（≤12s）
  const save = useCallback(async () => {
    if (!saved) return
    setSaving(true)
    setMessage(null)
    const cfg: RuntimeConfig = {
      version: saved.version,
      filters: rules,
      unknown,
      redact,
      record_host: recordHost.trim(),
      plugins: Object.entries(pluginEnabled).map(([id, enabled]) => {
        const prev = saved.plugins.find((p) => p.id === id)
        return { id, enabled, reload_token: prev?.reload_token ?? 0 }
      }),
    }
    const r = await putRuntimeConfig(cfg)
    setSaving(false)
    if (!r.ok) {
      setMessage({ kind: 'err', text: `保存失败：${r.error ?? '未知错误'}（编辑内容已保留）` })
      return
    }
    setDirty(false)
    setMessage({ kind: 'wait', text: '已保存——等待扩展进程应用（约 2 秒）…' })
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
          setPlugins(resp.applied.plugins ?? [])
        }
        if ((resp.applied?.version ?? -1) >= ver || Date.now() > deadline) {
          window.clearInterval(pollTimer.current!)
          pollTimer.current = null
          setApplying(false)
          if ((resp.applied?.version ?? -1) >= ver) {
            setMessage({ kind: 'ok', text: `已生效（v${ver}，${new Date(resp.applied!.applied_at).toLocaleTimeString('zh-CN', { hour12: false })}）` })
          } else {
            setMessage({ kind: 'err', text: '保存成功，但扩展进程尚未回执（未运行或失联）——重启 capture 后自动应用。' })
          }
        }
      } catch { /* 轮询闪断：等下一轮 */ }
    }, 1500)
  }, [saved, rules, unknown, redact, recordHost, pluginEnabled])

  const revert = useCallback(() => { void load(); setMessage(null) }, [load])

  const addRule = (mode: RuleMode, value: string, exclude = false) => {
    const v = value.trim()
    if (!v) return
    setRules((prev) => [...prev, { mode, value: v, exclude }])
    setNewRule('')
    setDirty(true)
  }
  const toggleExclude = (i: number) => {
    setRules((prev) => prev.map((r, j) => (j === i ? { ...asRule(r), exclude: !asRule(r).exclude } : r)))
    setDirty(true)
  }
  const removeRule = (i: number) => {
    setRules((prev) => prev.filter((_, j) => j !== i))
    setDirty(true)
  }

  const pluginToggle = (id: string, enabled: boolean) => {
    setPluginEnabled((prev) => ({ ...prev, [id]: enabled }))
    setDirty(true)
  }
  const doReload = async (id: string) => {
    const r = await reloadPlugin(id)
    if (r.ok) {
      setMessage({ kind: 'wait', text: `已请求重载 ${id}——等待扩展应用（在途会话按原版本收尾）…` })
    } else {
      setMessage({ kind: 'err', text: `重载请求失败：${r.error}` })
    }
  }

  const appliedMatch = appliedVersion !== null && saved !== null && appliedVersion >= saved.version && !dirty

  const statusLine = useMemo(() => {
    if (loadError) return <Alert type="warning" showIcon title={loadError} />
    if (appliedVersion === null) {
      return <Alert type="info" showIcon title="扩展进程未回执（capture 未运行或刚启动）——此处保存的配置会在下次运行时应用。" />
    }
    return appliedMatch
      ? <Alert type="success" showIcon title={<span>已生效 v{appliedVersion}{appliedAt ? ` · ${new Date(appliedAt).toLocaleTimeString('zh-CN', { hour12: false })}` : ''}</span>} />
      : <Alert type="warning" showIcon title={`保存 v${saved?.version ?? '?'} / 已生效 v${appliedVersion}——存在未应用或未保存的变更。`} />
  }, [appliedVersion, appliedAt, appliedMatch, saved, loadError])

  if (loading) return <div className="dash-empty center"><Spin /></div>

  return (
    <div className="settings">
      <div className="settings-head">
        <h2 className="dash-title">运行设置</h2>
        <span className="cc-meta">保存 → 扩展进程 ≤2 秒应用 → 回执核对生效；全程不停 capture</span>
      </div>
      {statusLine}
      {message && <Alert className="drill-banner" type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'} showIcon title={message.text} />}

      <section className="cc-section">
        <header className="cc-section-head">
          <span className="cc-section-toggle"><AimOutlined /> 监听目标</span>
          <span className="cc-meta">接管对之后新建的连接生效（每条连接建立时定死）；已接管连接的新请求按最新规则决定是否观测</span>
        </header>
        <div className="settings-body">
          <p className="cc-hint">
            <b>程序名</b>：可执行文件名完全相等（加 <code>at</code> 就只抓叫 at 的程序，不误伤）；
            <b>路径正则</b>：完整路径按正则匹配（字面量 = 子串，如 <code>artifacttrace</code>；正则如 <code>^/Applications/Slack</code>）；
            <b>PID</b>：进程号精确。空列表 = 不接管任何新连接。
          </p>
          <div className="rule-list">
            {rules.map((r, i) => {
              const rule = asRule(r)
              const legacy = typeof r === 'string'
              return (
                <div key={i} className="rule-row">
                  <Tag variant="filled" color={rule.exclude ? 'red' : 'blue'}>{MODE_LABEL[rule.mode]}{legacy ? '·旧' : ''}</Tag>
                  <code className="rule-value mono">{rule.value}</code>
                  <Tooltip title={rule.exclude ? '改为纳入' : '改为排除'}><Button size="small" onClick={() => toggleExclude(i)}>{rule.exclude ? '纳入' : '排除'}</Button></Tooltip>
                  <Tooltip title="删除"><Button size="small" danger icon={<DeleteOutlined />} onClick={() => removeRule(i)} /></Tooltip>
                </div>
              )
            })}
            {rules.length === 0 && <p className="cc-hint">（空——不接管任何新连接）</p>}
          </div>
          <div className="rule-add">
            <Segmented value={newMode} onChange={(v) => setNewMode(v as RuleMode)}
              options={[{ label: '程序名', value: 'name' }, { label: '路径正则', value: 'path' }, { label: 'PID', value: 'pid' }]} />
            <Input className="rule-input" placeholder={newMode === 'name' ? '如 at / codex' : newMode === 'path' ? '如 artifacttrace 或 ^/Users/…' : '如 12345'}
              value={newRule} onChange={(e) => setNewRule(e.target.value)}
              onPressEnter={() => addRule(newMode, newRule)} />
            <Button onClick={() => addRule(newMode, newRule)}>添加</Button>
            {PRESETS.filter((p) => !rules.some((r) => asRule(r).mode === 'name' && asRule(r).value === p)).map((p) => (
              <Button key={p} size="small" type="dashed" onClick={() => addRule('name', p)}>+{p}</Button>
            ))}
          </div>
        </div>
      </section>

      <section className="cc-section">
        <header className="cc-section-head">
          <span className="cc-section-toggle"><AppstoreOutlined /> 自定义插件（dialects 目录）</span>
          <span className="cc-meta">重载后新会话用新版本；在途会话按原版本收尾</span>
        </header>
        <div className="settings-body">
          {plugins.length === 0
            ? <p className="cc-hint">部署机 dialects 目录暂无已装载插件（或 capture 未运行看不到状态）。更新 JS 文件后点「重新加载」，无需重启 capture。</p>
            : plugins.map((p) => (
              <div key={p.id} className="rule-row">
                <Switch size="small" checked={pluginEnabled[p.id] ?? p.enabled}
                  onChange={(v) => pluginToggle(p.id, v)} />
                <code className="rule-value mono">{p.id}</code>
                <span className="cc-meta">{p.name} · v{p.api_version} · {p.domains || '（无域名声明）'}</span>
                {p.loaded
                  ? <Tag variant="filled" color="green" icon={<CheckCircleOutlined />}>已装载</Tag>
                  : p.error
                    ? <Tooltip title={p.error}><Tag variant="filled" color="red">装载失败</Tag></Tooltip>
                    : <Tag variant="filled">{p.enabled ? '待装载' : '已停用'}</Tag>}
                <Button size="small" icon={<ReloadOutlined />} onClick={() => void doReload(p.id)}>重新加载</Button>
              </div>
            ))}
        </div>
      </section>

      <section className="cc-section">
        <header className="cc-section-head">
          <span className="cc-section-toggle"><AppstoreOutlined /> 未识别流量记录</span>
          <span className="cc-meta">对之后到达的请求生效；同一请求固定一份策略</span>
        </header>
        <div className="settings-body">
          <Segmented value={unknown} onChange={(v) => { setUnknown(v as UnknownMode); setDirty(true) }}
            options={[
              { label: '日常采样 · SAMPLE', value: 'sample' },
              { label: '开发录制 · FULL', value: 'full' },
              { label: '不记录 · NONE', value: 'off' },
            ]} />
          <p className="cc-hint">{UNKNOWN_DESC[unknown]}</p>
          <div className="settings-row">
            <span className="settings-label">FULL 收窄 host（可选）</span>
            <Input className="rule-input" placeholder="如 api.example.com（留空 = 全部）" value={recordHost}
              onChange={(e) => { setRecordHost(e.target.value); setDirty(true) }} disabled={unknown !== 'full'} />
          </div>
          <div className="settings-row">
            <span className="settings-label">Header 脱敏（export --redact 同款；落盘原样，导出时脱敏）</span>
            <Switch size="small" checked={redact} onChange={(v) => { setRedact(v); setDirty(true) }} />
          </div>
          <p className="cc-hint">已识别 LLM 调用不受此档影响（始终完整记录）；切换不清理历史、不重置配额。</p>
        </div>
      </section>

      <div className="settings-actions">
        <Button type="primary" icon={<SaveOutlined />} loading={saving || applying} disabled={!dirty}
          onClick={() => void save()}>保存并应用</Button>
        <Button icon={<UndoOutlined />} disabled={!dirty} onClick={revert}>撤销修改</Button>
        {dirty && <span className="cc-meta">有未保存的修改</span>}
      </div>
    </div>
  )
}
