import { useCallback, useEffect, useState } from 'react'
import { Alert, Button, Drawer, Empty, Spin, Table, Tag } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { SearchOutlined } from '@ant-design/icons'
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
  const [body, setBody] = useState('')
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState('')
  useEffect(() => {
    if (!open || !loader) { setBody(''); setError(''); return }
    setLoading(true); setError('')
    loader().then(setBody).catch(() => setError('读取失败')).finally(() => setLoading(false))
  }, [open, loader])
  return (
    <Drawer title={title} size="min(760px, 92vw)" open={open} onClose={onClose}>
      {error && <Alert type="error" showIcon title={error} />}
      {loading ? <div className="center"><Spin /></div>
        : body ? <JsonView text={body} name="Raw" />
        : <Empty description="无内容" image={Empty.PRESENTED_IMAGE_SIMPLE} />}
    </Drawer>
  )
}

export function GenericCallsTable() {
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
      ? { title: `未识别调用 #${id} · ${what}（原始体）`, loader: () => fetchBlob(ref) }
      : { title: what, loader: null })
  }, [])

  const columns: ColumnsType<GenericCallRow> = [
    { title: '时间', dataIndex: 'ts_ms', width: 90, render: timeLabel },
    { title: 'Host', dataIndex: 'host', width: 200, render: (v: string) => <span className="mono">{v}</span> },
    { title: '路径', dataIndex: 'path', width: 180, ellipsis: true, render: (v: string) => <span className="mono">{v}</span> },
    { title: '模型', dataIndex: 'model', width: 130, render: (v: string) => v ? <Tag color="geekblue">{v}</Tag> : <span style={{ color: '#999' }}>—</span> },
    { title: '进程', dataIndex: 'process_name', width: 130, ellipsis: true, render: (v: string | null) => processLabel(v) },
    { title: '请求', dataIndex: 'req_bytes', width: 80, align: 'right', render: fmtBytes },
    { title: '响应', dataIndex: 'resp_bytes', width: 80, align: 'right', render: fmtBytes },
    {
      title: '', key: 'act', width: 120,
      render: (_, r) => <>
        {r.req_blob_ref && <Button type="link" size="small" onClick={() => openBlob(r.req_blob_ref, '请求', r.id)}>请求</Button>}
        {r.resp_blob_ref && <Button type="link" size="small" onClick={() => openBlob(r.resp_blob_ref, '响应', r.id)}>响应</Button>}
      </>,
    },
  ]

  return (
    <div>
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 10 }}>
        <span style={{ fontSize: 12, color: '#888' }}>
          六键指纹命中但四家形状都不认领的 LLM 流量（不参与 tokens/缓存统计）
        </span>
        <span style={{ flex: 1 }} />
        <Button size="small" icon={<SearchOutlined />} onClick={() => setRefreshKey(k => k + 1)}>刷新</Button>
      </div>
      {error && <Alert type="warning" showIcon title="读取失败，请刷新重试。" />}
      <Table<GenericCallRow> rowKey="id" size="small" columns={columns} dataSource={rows}
        loading={loading} pagination={{ pageSize: 20, hideOnSinglePage: true }}
        locale={{ emptyText: <Empty description="暂无未识别的 LLM 调用（四家形状全覆盖或无此类流量）" image={Empty.PRESENTED_IMAGE_SIMPLE} /> }} />
      <BodyDrawer open={!!drawer} title={drawer?.title ?? ''} loader={drawer?.loader ?? null}
        onClose={() => setDrawer(null)} />
    </div>
  )
}

export function UnknownSamplesTable() {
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
    { title: '时间', dataIndex: 'ts_ms', width: 90, render: (v: number | null) => v ? timeLabel(v) : '—' },
    { title: 'Host', dataIndex: 'host', width: 240, render: (v: string | null) => <span className="mono">{v ?? '—'}</span> },
    { title: '大小', dataIndex: 'size', width: 90, align: 'right', render: fmtBytes },
    { title: '文件', dataIndex: 'file', ellipsis: true, render: (v: string) => <span className="mono" style={{ fontSize: 11 }}>{v}</span> },
    {
      title: '', key: 'act', width: 80,
      render: (_, r) => <Button type="link" size="small" onClick={() =>
        setDrawer({ title: `采样 · ${r.host ?? ''}`, loader: () => fetchSampleFile(r.file) })}>查看</Button>,
    },
  ]

  return (
    <div>
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 10, flexWrap: 'wrap' }}>
        <span style={{ fontSize: 12, color: '#888' }}>
          未识别流量的成对采样（./samples，FULL 档全留）· 最近 {rows.length} 份
          ({Object.entries(hostCount).sort((a, b) => b[1] - a[1]).slice(0, 5).map(([h, c]) => `${h}×${c}`).join(' ')})
        </span>
        <span style={{ flex: 1 }} />
        <Button size="small" icon={<SearchOutlined />} onClick={() => setRefreshKey(k => k + 1)}>刷新</Button>
      </div>
      {error && <Alert type="warning" showIcon title="读取失败，请刷新重试。" />}
      <Table<SampleFile> rowKey="file" size="small" columns={columns} dataSource={rows}
        loading={loading} pagination={{ pageSize: 20, hideOnSinglePage: true }} />
      <BodyDrawer open={!!drawer} title={drawer?.title ?? ''} loader={drawer?.loader ?? null}
        onClose={() => setDrawer(null)} />
    </div>
  )
}
