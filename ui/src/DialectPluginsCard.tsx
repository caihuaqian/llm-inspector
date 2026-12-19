import { useCallback, useEffect, useRef, useState } from 'react'
import { Alert, Button, Checkbox, Input, Modal, Popconfirm, Select, Switch, Tag, Tooltip } from 'antd'
import {
  ApiOutlined, CodeOutlined, DeleteOutlined, EditOutlined,
  ReloadOutlined, UndoOutlined, UploadOutlined,
} from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import i18n from './i18n'
import {
  deleteDialect, fetchDialects, fetchDialectSource, fetchRoutes,
  importDialectZip, putRoutes, reloadDialect,
} from './api'
import type { DialectPluginItem, RouteMatch, RouteRule } from './types'

/**
 * 125 号：方言插件包管理卡片（#settings）。
 * 官方主包零内置方言；用户在此导入生态开发者发布的独立 .zip 插件包，
 * 并可图形化配置域名/路径、启停、查看源码、重载与卸载。
 */

type PathMode = 'path' | 'path_prefix' | 'path_suffix' | 'path_contains'

interface RouteDraft {
  dialect: DialectPluginItem
  ruleId: string
  hosts: string
  methods: string[]
  pathMode: PathMode
  pathValue: string
  conversationKey: string
  source: string
  provider: string
}

function summarizeMatch(r: RouteRule | undefined): string {
  if (!r) return i18n.t('dialects.unboundRoute')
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

function toDraft(d: DialectPluginItem, r?: RouteRule): RouteDraft {
  const m: RouteMatch = r?.match ?? {}
  let pathMode: PathMode = 'path_prefix'
  let pathValue = ''
  if (m.path) { pathMode = 'path'; pathValue = m.path }
  else if (m.path_prefix) { pathMode = 'path_prefix'; pathValue = m.path_prefix }
  else if (m.path_suffix?.length) { pathMode = 'path_suffix'; pathValue = m.path_suffix.join(', ') }
  else if (m.path_contains?.length) { pathMode = 'path_contains'; pathValue = m.path_contains.join(', ') }
  return {
    dialect: d,
    ruleId: r?.id ?? `dialect-${d.id}`,
    hosts: (m.hosts ?? []).join('\n'),
    methods: m.methods?.length ? m.methods.map((x) => x.toUpperCase()) : ['POST'],
    pathMode,
    pathValue,
    conversationKey: r?.conversation_key ?? 'flow',
    source: r?.source ?? '',
    provider: r?.provider ?? `dialect:${d.id}`,
  }
}

function defaultRouteToDraft(d: DialectPluginItem): RouteDraft | null {
  const raw = d.default_route
  if (!raw || typeof raw !== 'object') return null
  const rm = (raw.match && typeof raw.match === 'object' ? raw.match : {}) as Record<string, unknown>
  const normMatch: RouteMatch = {
    hosts: Array.isArray(rm.hosts) ? rm.hosts.map(String) : undefined,
    methods: Array.isArray(rm.methods) ? rm.methods.map(String) : undefined,
    path: typeof rm.path === 'string' ? rm.path : undefined,
    path_prefix: typeof rm.pathPrefix === 'string' ? rm.pathPrefix : (typeof rm.path_prefix === 'string' ? rm.path_prefix : undefined),
    path_suffix: Array.isArray(rm.pathSuffix) ? rm.pathSuffix.map(String) : (Array.isArray(rm.path_suffix) ? rm.path_suffix.map(String) : undefined),
    path_contains: Array.isArray(rm.pathContains) ? rm.pathContains.map(String) : (Array.isArray(rm.path_contains) ? rm.path_contains.map(String) : undefined),
  }
  const fakeRule: RouteRule = {
    id: `dialect-${d.id}`,
    enabled: d.enabled,
    match: normMatch,
    target: `dialect:${d.id}`,
    conversation_key: typeof raw.conversation_key === 'string' ? raw.conversation_key : 'flow',
    source: typeof raw.source === 'string' ? raw.source : '',
    provider: typeof raw.provider === 'string' ? raw.provider : `dialect:${d.id}`,
  }
  return toDraft(d, fakeRule)
}

function draftToRule(draft: RouteDraft, enabled: boolean): RouteRule {
  const hosts = draft.hosts.split(/[\n,]+/).map((s) => s.trim()).filter(Boolean)
  const listVal = draft.pathValue.split(/[\n,]+/).map((s) => s.trim()).filter(Boolean)
  const match: RouteMatch = {}
  if (hosts.length) match.hosts = hosts
  if (draft.methods.length) match.methods = draft.methods
  if (draft.pathMode === 'path' && draft.pathValue.trim()) match.path = draft.pathValue.trim()
  else if (draft.pathMode === 'path_prefix' && draft.pathValue.trim()) match.path_prefix = draft.pathValue.trim()
  else if (draft.pathMode === 'path_suffix' && listVal.length) match.path_suffix = listVal
  else if (draft.pathMode === 'path_contains' && listVal.length) match.path_contains = listVal
  return {
    id: draft.ruleId,
    enabled,
    match,
    target: `dialect:${draft.dialect.id}`,
    conversation_key: draft.conversationKey.trim() || 'flow',
    source: draft.source.trim() || undefined,
    provider: draft.provider.trim() || `dialect:${draft.dialect.id}`,
  }
}

export function DialectPluginsCard({
  refreshKey = 0,
  onRoutesChanged,
}: {
  refreshKey?: number
  onRoutesChanged?: () => void
}) {
  const { t } = useTranslation()
  const [dialects, setDialects] = useState<DialectPluginItem[]>([])
  const [dialectsDir, setDialectsDir] = useState('')
  const [importing, setImporting] = useState(false)
  const [busyId, setBusyId] = useState<string | null>(null)
  const [message, setMessage] = useState<{ kind: 'ok' | 'err' | 'wait'; text: string } | null>(null)
  const [editDraft, setEditDraft] = useState<RouteDraft | null>(null)
  const [savingRoute, setSavingRoute] = useState(false)
  const [sourceModal, setSourceModal] = useState<{ id: string; source: string; manifest: string } | null>(null)
  const fileInputRef = useRef<HTMLInputElement | null>(null)

  const load = useCallback(async () => {
    try {
      const resp = await fetchDialects()
      setDialects(resp.dialects)
      setDialectsDir(resp.dialects_dir)
    } catch {
      // 读失败时不抢占主设置页错误提示
    }
  }, [])

  useEffect(() => { void load() }, [load, refreshKey])

  const scheduleRefresh = () => {
    window.setTimeout(() => {
      void load()
      onRoutesChanged?.()
    }, 2400)
  }

  const onPickFile = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0]
    e.target.value = ''
    if (!file) return
    setImporting(true)
    setMessage(null)
    const res = await importDialectZip(file)
    setImporting(false)
    if (!res.ok) {
      setMessage({ kind: 'err', text: t('dialects.importFailed', { error: res.error ?? t('common.unknownError') }) })
      return
    }
    setMessage({
      kind: 'ok',
      text: t(res.upgraded ? 'dialects.upgradedOk' : 'dialects.importedOk', {
        name: res.name ?? res.id,
        version: res.version ? ` v${res.version}` : '',
      }),
    })
    await load()
    onRoutesChanged?.()
    scheduleRefresh()
  }

  const onToggle = async (d: DialectPluginItem, enabled: boolean) => {
    setBusyId(d.id)
    setMessage(null)
    try {
      const resp = await fetchRoutes()
      const saved = resp.saved
      if (!saved) {
        setMessage({ kind: 'err', text: t('dialects.noRoutesFile') })
        return
      }
      const target = `dialect:${d.id}`
      const nextRoutes = saved.routes.map((r) => (r.target === target ? { ...r, enabled } : r))
      const put = await putRoutes({ ...saved, routes: nextRoutes })
      if (!put.ok) {
        setMessage({ kind: 'err', text: t('dialects.toggleFailed', { error: put.error ?? t('common.unknownError') }) })
        return
      }
      setMessage({ kind: 'wait', text: t(enabled ? 'dialects.enabledWaiting' : 'dialects.disabledWaiting', { name: d.name }) })
      await load()
      onRoutesChanged?.()
      scheduleRefresh()
    } finally {
      setBusyId(null)
    }
  }

  const onSaveRoute = async () => {
    if (!editDraft) return
    setSavingRoute(true)
    setMessage(null)
    try {
      const resp = await fetchRoutes()
      const saved = resp.saved
      if (!saved) {
        setMessage({ kind: 'err', text: t('dialects.readRoutesFailed') })
        return
      }
      const target = `dialect:${editDraft.dialect.id}`
      const existing = saved.routes.find((r) => r.id === editDraft.ruleId || r.target === target)
      const nextRule = draftToRule(editDraft, existing ? existing.enabled : true)
      const existsIdx = saved.routes.findIndex((r) => r.id === existing?.id)
      const nextRoutes = [...saved.routes]
      if (existsIdx >= 0) {
        nextRoutes[existsIdx] = nextRule
      } else {
        const autoIdx = nextRoutes.findIndex((r) => r.target === 'auto')
        if (autoIdx >= 0) nextRoutes.splice(autoIdx, 0, nextRule)
        else nextRoutes.push(nextRule)
      }
      const put = await putRoutes({ ...saved, routes: nextRoutes })
      if (!put.ok) {
        setMessage({ kind: 'err', text: t('dialects.saveRouteFailed', { error: put.error ?? t('common.unknownError') }) })
        return
      }
      setEditDraft(null)
      setMessage({ kind: 'ok', text: t('dialects.saveRouteOk', { name: editDraft.dialect.name }) })
      await load()
      onRoutesChanged?.()
      scheduleRefresh()
    } finally {
      setSavingRoute(false)
    }
  }

  const onReload = async (d: DialectPluginItem) => {
    setBusyId(d.id)
    const r = await reloadDialect(d.id)
    setBusyId(null)
    setMessage(r.ok
      ? { kind: 'wait', text: t('dialects.reloadWaiting', { name: d.name }) }
      : { kind: 'err', text: t('dialects.reloadFailed', { error: r.error ?? t('common.unknownError') }) })
    if (r.ok) scheduleRefresh()
  }

  const onDelete = async (d: DialectPluginItem) => {
    setBusyId(d.id)
    const r = await deleteDialect(d.id)
    setBusyId(null)
    if (!r.ok) {
      setMessage({ kind: 'err', text: t('dialects.deleteFailed', { error: r.error ?? t('common.unknownError') }) })
      return
    }
    setMessage({ kind: 'ok', text: t('dialects.deleteOk', { name: d.name }) })
    await load()
    onRoutesChanged?.()
    scheduleRefresh()
  }

  const onViewSource = async (d: DialectPluginItem) => {
    try {
      const resp = await fetchDialectSource(d.id)
      setSourceModal({
        id: d.id,
        source: resp.source,
        manifest: resp.manifest ? JSON.stringify(resp.manifest, null, 2) : '',
      })
    } catch (e) {
      setMessage({ kind: 'err', text: t('dialects.readSourceFailed', { error: e instanceof Error ? e.message : String(e) }) })
    }
  }

  return (
    <section className="cc-section">
      <header className="cc-section-head">
        <span className="cc-section-toggle"><ApiOutlined /> {t('dialects.title')}</span>
        <span className="cc-meta">{t('dialects.meta')}</span>
      </header>
      <div className="settings-body">
        <input
          ref={fileInputRef}
          type="file"
          accept=".zip,application/zip"
          style={{ display: 'none' }}
          onChange={(e) => void onPickFile(e)}
        />
        <div className="settings-actions" style={{ marginTop: 0, justifyContent: 'space-between', flexWrap: 'wrap' }}>
          <Button
            type="primary"
            size="small"
            icon={<UploadOutlined />}
            loading={importing}
            onClick={() => fileInputRef.current?.click()}
          >
            {t('dialects.importBtn')}
          </Button>
          {dialectsDir && <span className="cc-meta mono">{t('dialects.dirLabel', { dir: dialectsDir })}</span>}
        </div>

        {message && (
          <Alert
            className="drill-banner"
            type={message.kind === 'ok' ? 'success' : message.kind === 'err' ? 'error' : 'info'}
            showIcon
            title={message.text}
          />
        )}

        <div className="rule-list">
          {dialects.map((d) => {
            const firstRoute = d.routes[0]
            return (
              <div key={d.id} className="rule-row" style={{ flexWrap: 'wrap', rowGap: 6 }}>
                <Tooltip title={d.routes.length === 0 ? t('dialects.switchTipUnbound') : (d.enabled ? t('dialects.switchTipDisable') : t('dialects.switchTipEnable'))}>
                  <Switch
                    size="small"
                    checked={d.enabled}
                    disabled={d.routes.length === 0 || busyId === d.id}
                    onChange={(v) => void onToggle(d, v)}
                  />
                </Tooltip>
                <strong>{d.name}</strong>
                {d.version && <Tag variant="filled" color="gold">v{d.version}</Tag>}
                <code className="mono cc-meta">{d.id}</code>
                {!d.has_script ? (
                  <Tag variant="filled" color="red">{t('dialects.statusMissing')}</Tag>
                ) : d.error ? (
                  <Tooltip title={d.error}><Tag variant="filled" color="red">{t('dialects.statusLoadFailed')}</Tag></Tooltip>
                ) : d.loaded ? (
                  <Tag variant="filled" color="green">{t('dialects.statusLoaded')}</Tag>
                ) : (
                  <Tag variant="filled">{d.enabled ? t('dialects.statusPending') : t('dialects.statusDisabled')}</Tag>
                )}
                <code className="rule-value mono">{summarizeMatch(firstRoute)}</code>
                <Button size="small" icon={<EditOutlined />} onClick={() => setEditDraft(toDraft(d, firstRoute))}>{t('common.edit')}</Button>
                {d.has_script && (
                  <Button size="small" icon={<CodeOutlined />} onClick={() => void onViewSource(d)}>{t('dialects.btnSource')}</Button>
                )}
                {d.has_script && d.enabled && (
                  <Button size="small" icon={<ReloadOutlined />} loading={busyId === d.id} onClick={() => void onReload(d)}>{t('dialects.btnReload')}</Button>
                )}
                <Popconfirm
                  title={t('dialects.uninstallTitle', { name: d.name })}
                  description={t('dialects.uninstallDesc')}
                  onConfirm={() => void onDelete(d)}
                >
                  <Button size="small" danger icon={<DeleteOutlined />} loading={busyId === d.id} />
                </Popconfirm>
                {(d.description || d.author) && (
                  <div className="cc-meta" style={{ flexBasis: '100%', paddingLeft: 38 }}>
                    {d.description}{d.author ? t('dialects.authorSuffix', { author: d.author }) : ''}
                  </div>
                )}
              </div>
            )
          })}
          {dialects.length === 0 && (
            <p className="cc-hint">
              {t('dialects.emptyHint')}
            </p>
          )}
        </div>
      </div>

      <Modal
        open={editDraft !== null}
        title={editDraft ? t('dialects.modalConfigTitle', { name: editDraft.dialect.name, id: editDraft.dialect.id }) : ''}
        okText={t('common.saveAndApply')}
        cancelText={t('common.cancel')}
        confirmLoading={savingRoute}
        onOk={() => void onSaveRoute()}
        onCancel={() => setEditDraft(null)}
        width={560}
      >
        {editDraft && (
          <div className="settings-body" style={{ padding: '4px 0' }}>
            <div className="settings-row" style={{ alignItems: 'flex-start' }}>
              <span className="settings-label">{t('dialects.fieldHosts')}</span>
              <Input.TextArea
                className="mono"
                rows={3}
                value={editDraft.hosts}
                placeholder={t('dialects.fieldHostsPlaceholder')}
                onChange={(e) => setEditDraft({ ...editDraft, hosts: e.target.value })}
              />
            </div>
            <div className="settings-row">
              <span className="settings-label">{t('dialects.fieldMethods')}</span>
              <Checkbox.Group
                options={['POST', 'GET']}
                value={editDraft.methods}
                onChange={(vals) => setEditDraft({ ...editDraft, methods: vals.map(String) })}
              />
            </div>
            <div className="settings-row">
              <span className="settings-label">{t('dialects.fieldPath')}</span>
              <div style={{ display: 'flex', gap: 8, flex: 1 }}>
                <Select
                  size="small"
                  style={{ width: 120 }}
                  value={editDraft.pathMode}
                  onChange={(v) => setEditDraft({ ...editDraft, pathMode: v })}
                  options={[
                    { label: t('dialects.pathModeExact'), value: 'path' },
                    { label: t('dialects.pathModePrefix'), value: 'path_prefix' },
                    { label: t('dialects.pathModeSuffix'), value: 'path_suffix' },
                    { label: t('dialects.pathModeContains'), value: 'path_contains' },
                  ]}
                />
                <Input
                  size="small"
                  className="mono"
                  value={editDraft.pathValue}
                  placeholder="/backend-api/f/conversation"
                  onChange={(e) => setEditDraft({ ...editDraft, pathValue: e.target.value })}
                />
              </div>
            </div>
            <div className="settings-row">
              <span className="settings-label">{t('dialects.fieldConvKey')}</span>
              <Input
                size="small"
                className="mono"
                value={editDraft.conversationKey}
                placeholder="flow / query:gsessionid"
                onChange={(e) => setEditDraft({ ...editDraft, conversationKey: e.target.value })}
              />
            </div>
            <div className="settings-row">
              <span className="settings-label">{t('dialects.fieldSource')}</span>
              <Input
                size="small"
                className="mono"
                value={editDraft.source}
                placeholder={t('dialects.fieldSourcePlaceholder')}
                onChange={(e) => setEditDraft({ ...editDraft, source: e.target.value })}
              />
            </div>
            <div className="settings-row">
              <span className="settings-label">{t('dialects.fieldProvider')}</span>
              <Input
                size="small"
                className="mono"
                value={editDraft.provider}
                placeholder={t('dialects.fieldProviderPlaceholder')}
                onChange={(e) => setEditDraft({ ...editDraft, provider: e.target.value })}
              />
            </div>
            {editDraft.dialect.default_route && (
              <div style={{ marginTop: 4 }}>
                <Button
                  size="small"
                  icon={<UndoOutlined />}
                  onClick={() => {
                    const reset = defaultRouteToDraft(editDraft.dialect)
                    if (reset) setEditDraft(reset)
                  }}
                >
                  {t('dialects.restoreDefault')}
                </Button>
              </div>
            )}
          </div>
        )}
      </Modal>

      <Modal
        open={sourceModal !== null}
        title={sourceModal ? t('dialects.modalSourceTitle', { id: sourceModal.id }) : ''}
        footer={null}
        onCancel={() => setSourceModal(null)}
        width={760}
      >
        {sourceModal && (
          <div className="settings-body" style={{ padding: 0 }}>
            {sourceModal.manifest && (
              <>
                <div className="cc-meta">manifest.json</div>
                <pre className="mono" style={{ maxHeight: 180, overflow: 'auto', fontSize: 12, padding: 10, borderRadius: 8, background: 'var(--bg-subtle, #f6f7f9)' }}>
                  {sourceModal.manifest}
                </pre>
              </>
            )}
            <div className="cc-meta">{sourceModal.id}.js</div>
            <pre className="mono" style={{ maxHeight: 420, overflow: 'auto', fontSize: 12, padding: 10, borderRadius: 8, background: 'var(--bg-subtle, #f6f7f9)' }}>
              {sourceModal.source}
            </pre>
          </div>
        )}
      </Modal>
    </section>
  )
}
