import { useCallback, useEffect, useState } from 'react'
import { Alert, Button, Drawer, Empty, Spin, Table, Tag } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { SearchOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import {
  fetchBlob, fetchGenericCalls, fetchSampleFile, fetchUnknownSamples,
} from './api'
import type { GenericCallRow, SampleFile } from './api'
import { processLabel, timeLabel } from './display'
import { JsonView } from './JsonView'

/**
 * 69 号：「未识别 LLM」（generic_calls 薄行）与「Unknown 采样」（./samples）
 * 两张表 + 详情抽屉（原始体查看）。不进 calls、不参与用量统计——
 * 看见但没读懂的流量在这里。
 */

function fmtBytes(n: number): string {
  if (n >= 1_048_576) return (n / 1_048_576).toFixed(1) + 'MB'
  if (n >= 1024) return (n / 1024).toFixed(1) + 'KB'
  return `${n}B`
}

/** 详情抽屉：按需拉原始体（blob ref 或采样文件） */
function BodyDrawer({ open, title, onClose, loader }: {
  open: boolean; title: string; onClose: () => void
  loader: (() => Promise<string>) | null
}) {
  const { t } = useTranslation()
  const [body, setBody] = useState('')
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState('')
  useEffect(() => {
    if (!open || !loader) { setBody(''); setError(''); return }
    setLoading(true); setError('')
    loader().then(setBody).catch(() => setError(t('common.loadFailed'))).finally(() => setLoading(false))
  }, [open, loader, t])
  return (
    <Drawer title={title} size="min(760px, 92vw)" open={open} onClose={onClose}>
      {error && <Alert type="error" showIcon title={error} />}
      {loading ? <div className="center"><Spin /></div>
        : body ? <JsonView text={body} name="Raw" />
        : <Empty description={t('common.noContent')} image={Empty.PRESENTED_IMAGE_SIMPLE} />}
    </Drawer>
  )
}

export function GenericCallsTable() {
  const { t } = useTranslation()
  const [rows, setRows] = useState<GenericCallRow[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)
  const [drawer, setDrawer] = useState<{ title: string; loader: (() => Promise<string>) | null } | null>(null)
  const [refreshKey, setRefreshKey] = useState(0)

  useEffect(() => {
    setLoading(true); setError(false)
    fetchGenericCalls().then(setRows).catch(() => setError(true)).finally(() => setLoading(false))
  }, [refreshKey])

  const openBlob = useCallback((ref: string | null, what: string, id: number) => {
    setDrawer(ref
      ? { title: t('unknown.genericDrawerTitle', { id, what }), loader: () => fetchBlob(ref) }
      : { title: what, loader: null })
  }, [t])

  const columns: ColumnsType<GenericCallRow> = [
    { title: t('unknown.colTime'), dataIndex: 'ts_ms', width: 90, render: timeLabel },
    { title: t('unknown.colHost'), dataIndex: 'host', width: 200, render: (v: string) => <span className="mono">{v}</span> },
    { title: t('unknown.colPath'), dataIndex: 'path', width: 180, ellipsis: true, render: (v: string) => <span className="mono">{v}</span> },
    { title: t('unknown.colModel'), dataIndex: 'model', width: 130, render: (v: string) => v ? <Tag color="geekblue">{v}</Tag> : <span style={{ color: '#999' }}>—</span> },
    { title: t('unknown.colProcess'), dataIndex: 'process_name', width: 130, ellipsis: true, render: (v: string | null) => processLabel(v) },
    { title: t('unknown.colReq'), dataIndex: 'req_bytes', width: 80, align: 'right', render: fmtBytes },
    { title: t('unknown.colResp'), dataIndex: 'resp_bytes', width: 80, align: 'right', render: fmtBytes },
    {
      title: '', key: 'act', width: 120,
      render: (_, r) => <>
        {r.req_blob_ref && <Button type="link" size="small" onClick={() => openBlob(r.req_blob_ref, t('unknown.colReq'), r.id)}>{t('unknown.colReq')}</Button>}
        {r.resp_blob_ref && <Button type="link" size="small" onClick={() => openBlob(r.resp_blob_ref, t('unknown.colResp'), r.id)}>{t('unknown.colResp')}</Button>}
      </>,
    },
  ]

  return (
    <div>
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 10 }}>
        <span style={{ fontSize: 12, color: '#888' }}>
          {t('unknown.genericHint')}
        </span>
        <span style={{ flex: 1 }} />
        <Button size="small" icon={<SearchOutlined />} onClick={() => setRefreshKey(k => k + 1)}>{t('common.refresh')}</Button>
      </div>
      {error && <Alert type="warning" showIcon title={t('common.loadFailedRetry')} />}
      <Table<GenericCallRow> rowKey="id" size="small" columns={columns} dataSource={rows}
        loading={loading} pagination={{ pageSize: 20, hideOnSinglePage: true }}
        locale={{ emptyText: <Empty description={t('unknown.genericEmpty')} image={Empty.PRESENTED_IMAGE_SIMPLE} /> }} />
      <BodyDrawer open={!!drawer} title={drawer?.title ?? ''} loader={drawer?.loader ?? null}
        onClose={() => setDrawer(null)} />
    </div>
  )
}

export function UnknownSamplesTable() {
  const { t } = useTranslation()
  const [rows, setRows] = useState<SampleFile[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState(false)
  const [drawer, setDrawer] = useState<{ title: string; loader: (() => Promise<string>) | null } | null>(null)
  const [refreshKey, setRefreshKey] = useState(0)

  useEffect(() => {
    setLoading(true); setError(false)
    fetchUnknownSamples().then(setRows).catch(() => setError(true)).finally(() => setLoading(false))
  }, [refreshKey])

  const hostCount = rows.reduce((acc, r) => {
    if (r.host) acc[r.host] = (acc[r.host] ?? 0) + 1
    return acc
  }, {} as Record<string, number>)

  const columns: ColumnsType<SampleFile> = [
    { title: t('unknown.colTime'), dataIndex: 'ts_ms', width: 90, render: (v: number | null) => v ? timeLabel(v) : '—' },
    { title: t('unknown.colHost'), dataIndex: 'host', width: 240, render: (v: string | null) => <span className="mono">{v ?? '—'}</span> },
    { title: t('unknown.colSize'), dataIndex: 'size', width: 90, align: 'right', render: fmtBytes },
    { title: t('unknown.colFile'), dataIndex: 'file', ellipsis: true, render: (v: string) => <span className="mono" style={{ fontSize: 11 }}>{v}</span> },
    {
      title: '', key: 'act', width: 80,
      render: (_, r) => <Button type="link" size="small" onClick={() =>
        setDrawer({ title: t('unknown.sampleDrawerTitle', { host: r.host ?? '' }), loader: () => fetchSampleFile(r.file) })}>{t('common.view')}</Button>,
    },
  ]

  return (
    <div>
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 10, flexWrap: 'wrap' }}>
        <span style={{ fontSize: 12, color: '#888' }}>
          {t('unknown.sampleHint', { count: rows.length })}
          {' '}({Object.entries(hostCount).sort((a, b) => b[1] - a[1]).slice(0, 5).map(([h, c]) => `${h}×${c}`).join(' ')})
        </span>
        <span style={{ flex: 1 }} />
        <Button size="small" icon={<SearchOutlined />} onClick={() => setRefreshKey(k => k + 1)}>{t('common.refresh')}</Button>
      </div>
      {error && <Alert type="warning" showIcon title={t('common.loadFailedRetry')} />}
      <Table<SampleFile> rowKey="file" size="small" columns={columns} dataSource={rows}
        loading={loading} pagination={{ pageSize: 20, hideOnSinglePage: true }} />
      <BodyDrawer open={!!drawer} title={drawer?.title ?? ''} loader={drawer?.loader ?? null}
        onClose={() => setDrawer(null)} />
    </div>
  )
}
