import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Alert, Button, Input, Segmented, Spin, Switch, Tag, Tooltip } from 'antd'
import { AimOutlined, AppstoreOutlined, DeleteOutlined, SaveOutlined, UndoOutlined } from '@ant-design/icons'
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

// 53 号：预设走 name 模式（basename 精确——这些进程名唯一；Edge 的 helper
// 名带后缀不适合 name 模式，故不在预设里）
const PRESETS = ['codex', 'claude', 'agy']

// 89 号：Linux 预设走 path 尾锚/目录成分正则——claude 的宽式同时覆盖
// npm 布局（claude.exe）与自更新版本目录（share/claude/versions/x.y.z）。
// 严禁放裸 +python/+node 预设（会误抓全机脚本）
const LINUX_PRESETS: { label: string; value: string }[] = [
  { label: '+claude', value: '/claude(/|\\.exe$|$)' },
  { label: '+codex', value: '/codex$' },
  { label: '+at', value: '/at$' },
]

const MODE_LABEL: Record<RuleMode, string> = {
  name: '程序名', path: '路径正则', cmdline: '命令行正则', pid: 'PID',
}

/** 89 号：Linux 双模式（path=exe 真实路径 / cmdline=完整启动命令） */
type Platform = 'macos' | 'linux' | 'other'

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
  const [platform, setPlatform] = useState<Platform>('macos')
  const [routesRefreshKey, setRoutesRefreshKey] = useState(0)
  const isLinux = platform === 'linux'
  const backendWord = isLinux ? '捕获后端' : '扩展进程'
  const pollTimer = useRef<number | null>(null)

  const load = useCallback(async () => {
    setLoading(true)
    setLoadError('')
    try {
      const resp = await fetchRuntimeConfig()
      setPlatform(resp.platform === 'linux' ? 'linux' : resp.platform === 'macos' ? 'macos' : 'other')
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
      setLoadError('读取配置失败——请确认本地 Inspector 服务（serve）已启动。')
    } finally {
      setLoading(false)
    }
  }, [])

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
        setMessage({ kind: 'err', text: 'Linux 仅支持路径正则与命令行正则——请先迁移/删除标记为「旧」的规则。' })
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
      setMessage({ kind: 'err', text: `保存失败：${r.error ?? '未知错误'}（编辑内容已保留）` })
      return
    }
    setDirty(false)
    setMessage({ kind: 'wait', text: `已保存——等待${backendWord}应用（约 2 秒）…` })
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
            setMessage({ kind: 'ok', text: `已生效（v${ver}，${new Date(resp.applied!.applied_at).toLocaleTimeString('zh-CN', { hour12: false })}）` })
          } else {
            setMessage({ kind: 'err', text: `保存成功，但${backendWord}尚未回执（未运行或失联）——重启 capture 后自动应用。` })
          }
        }
      } catch { /* 轮询闪断：等下一轮 */ }
    }, 1500)
  }, [saved, rules, unknown, redact, recordHost])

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
      return <Alert type="info" showIcon title={`${backendWord}未回执（capture 未运行或刚启动）——此处保存的配置会在下次运行时应用。`} />
    }
    return appliedMatch
      ? <Alert type="success" showIcon title={<span>已生效 v{appliedVersion}{appliedAt ? ` · ${new Date(appliedAt).toLocaleTimeString('zh-CN', { hour12: false })}` : ''}</span>} />
      : <Alert type="warning" showIcon title={`保存 v${saved?.version ?? '?'} / 已生效 v${appliedVersion}——存在未应用或未保存的变更。`} />
  }, [appliedVersion, appliedAt, appliedMatch, saved, loadError])

  if (loading) return <div className="dash-empty center"><Spin /></div>

  return (
    <div className="settings">
      <div className="settings-head">
        <span className="cc-meta">保存 → {backendWord} ≤2 秒应用 → 回执核对生效；全程不停 capture</span>
      </div>
      {statusLine}
      {message && <Alert type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'} showIcon title={message.text} />}

      <CaTrustSettingsCard />

      <section className="cc-section">
        <header className="cc-section-head">
          <span className="cc-section-toggle"><AimOutlined /> 监听目标</span>
          <span className="cc-meta">接管对之后新建的连接生效（每条连接建立时定死）；已接管连接的新请求按最新规则决定是否观测</span>
        </header>
        <div className="settings-body">
          {isLinux
            ? <p className="cc-hint">
                <b>路径正则</b>：匹配可执行程序真实路径 <code>/proc/&lt;pid&gt;/exe</code>（二进制工具推荐，如 <code>/at$</code>、<code>^/opt/agent/</code>）；
                <b>命令行正则</b>：匹配完整启动命令与参数（Python / Node 等脚本推荐，如 <code>agent/run\.py</code>）。空列表 = 不接管任何新连接。
              </p>
            : <p className="cc-hint">
                <b>程序名</b>：可执行文件名完全相等（加 <code>at</code> 就只抓叫 at 的程序，不误伤）；
                <b>路径正则</b>：完整路径按正则匹配（字面量 = 子串，如 <code>artifacttrace</code>；正则如 <code>^/Applications/Slack</code>）；
                <b>PID</b>：进程号精确。空列表 = 不接管任何新连接。
              </p>}
          <div className="rule-list">
            {rules.map((r, i) => {
              const rule = asRule(r)
              const legacy = typeof r === 'string'
              // 89 号：Linux 上 name/pid 为存量旧模式——name 可一键迁移，pid 提示删除
              const stale = isLinux && (rule.mode === 'name' || rule.mode === 'pid')
              return (
                <div key={i} className="rule-row">
                  <Tooltip title={stale ? 'Linux 已不支持该模式——保存前请迁移或删除（89 号双模式：路径正则 / 命令行正则）' : undefined}>
                    <Tag variant="filled" color={stale ? 'red' : rule.exclude ? 'red' : 'blue'}>{MODE_LABEL[rule.mode]}{legacy || stale ? '·旧' : ''}</Tag>
                  </Tooltip>
                  <code className="rule-value mono">{rule.value}</code>
                  {isLinux && rule.mode === 'name' && (
                    <Tooltip title={`迁移为等价的路径正则 /(${rule.value}|${rule.value}.exe)$（保留排除位）`}>
                      <Button size="small" onClick={() => migrateName(i)}>迁移</Button>
                    </Tooltip>
                  )}
                  <Tooltip title={rule.exclude ? '改为纳入' : '改为排除'}><Button size="small" onClick={() => toggleExclude(i)}>{rule.exclude ? '纳入' : '排除'}</Button></Tooltip>
                  <Tooltip title="删除"><Button size="small" danger icon={<DeleteOutlined />} onClick={() => removeRule(i)} /></Tooltip>
                </div>
              )
            })}
            {rules.length === 0 && <p className="cc-hint">（空——不接管任何新连接）</p>}
          </div>
          <div className="rule-add">
            <Segmented value={newMode} onChange={(v) => setNewMode(v as RuleMode)}
              options={isLinux
                ? [{ label: '路径正则', value: 'path' }, { label: '命令行正则', value: 'cmdline' }]
                : [{ label: '程序名', value: 'name' }, { label: '路径正则', value: 'path' }, { label: 'PID', value: 'pid' }]} />
            <Input className="rule-input" placeholder={isLinux
              ? (newMode === 'cmdline' ? '如 agent/run\\.py 或 node.*app\\.js（匹配 ps -ef 启动命令与参数）' : '如 /at$ 或 ^/opt/agent/（匹配可执行程序真实路径）')
              : (newMode === 'name' ? '如 at / codex' : newMode === 'path' ? '如 artifacttrace 或 ^/Users/…' : '如 12345')}
              value={newRule} onChange={(e) => setNewRule(e.target.value)}
              onPressEnter={() => addRule(newMode, newRule)} />
            <Button onClick={() => addRule(newMode, newRule)}>添加</Button>
            {isLinux
              ? LINUX_PRESETS.filter((p) => !rules.some((r) => asRule(r).mode === 'path' && asRule(r).value === p.value)).map((p) => (
                  <Button key={p.label} size="small" type="dashed" onClick={() => addRule('path', p.value)}>{p.label}</Button>
                ))
              : PRESETS.filter((p) => !rules.some((r) => asRule(r).mode === 'name' && asRule(r).value === p)).map((p) => (
                  <Button key={p} size="small" type="dashed" onClick={() => addRule('name', p)}>+{p}</Button>
                ))}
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
