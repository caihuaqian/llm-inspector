import { Table, Tooltip } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { CodeOutlined, RightOutlined, ToolOutlined } from '@ant-design/icons'
import type { CallRow } from './types'
import { dateLabel, durationLabel, fmtTokens, processLabel, providerInfo, stopReasonLabel, timeLabel } from './display'

export function ProviderBadge({ provider }: { provider: string }) {
  const info = providerInfo(provider)
  return <span className={`provider-badge provider-${info.tone}`}>{info.name}</span>
}

function CallStatus({ call }: { call: CallRow }) {
  if (call.parser_errors) return <Tooltip title={`parser_errors=${call.parser_errors}（原始数据仍可查看）`}><span className="call-status warning">解析异常</span></Tooltip>
  const { label, kind } = stopReasonLabel(call.stop_reason, call.completeness)
  const tip = call.stop_reason ? `${call.stop_reason} · ${call.provider}` : (call.completeness ?? undefined)
  const inner = kind === 'tool'
    ? <span className="call-status tool"><ToolOutlined />{label}</span>
    : kind === 'done'
      ? <span className="call-status">{label}</span>
      : <span className="call-status warning">{label}</span>
  return tip ? <Tooltip title={tip}>{inner}</Tooltip> : inner
}

const columns: ColumnsType<CallRow> = [
  { title: '#', dataIndex: 'id', width: 64, render: (v: number) => <span className="mono secondary" title={`calls.id=${v}（对 sqlite 记录的定位键）`}>#{v}</span> },
  { title: '模型 / 协议', key: 'model', width: 255,
    render: (_, row) => <div className="model-cell"><strong title={row.model}>{row.model || '未识别模型'}</strong>
      <span className="model-protocol"><ProviderBadge provider={row.provider} /><span>{providerInfo(row.provider).protocol}</span></span>
    </div> },
  { title: '发起进程', key: 'process', width: 160,
    render: (_, row) => <div className="process-cell"><span className="process-title" title={row.process_name || undefined}>
      <CodeOutlined />{processLabel(row.process_name)}</span><span className="cell-subtitle">{row.pid ? `PID ${row.pid}` : '未提供进程归属'}</span></div> },
  { title: '输入', dataIndex: 'input_tokens', width: 90, align: 'right', render: (v: number) => <span className="mono" title={v.toLocaleString()}>{v ? fmtTokens(v) : '—'}</span> },
  { title: '输出', dataIndex: 'output_tokens', width: 85, align: 'right', render: (v: number) => <span className="mono" title={v.toLocaleString()}>{v ? fmtTokens(v) : '—'}</span> },
  { title: '缓存读取', dataIndex: 'cache_read', width: 100, align: 'right', render: (v: number) => <span className="mono secondary" title={v.toLocaleString()}>{v ? fmtTokens(v) : '—'}</span> },
  { title: '耗时', dataIndex: 'duration_ms', width: 85, align: 'right', render: (v: number) => <span className="mono">{durationLabel(v)}</span> },
  { title: '状态', key: 'status', width: 132,
    render: (_, row) => <Tooltip title={row.stop_reason || row.completeness}><span><CallStatus call={row} /></span></Tooltip> },
  { title: '时间', dataIndex: 'ts_ms', width: 105,
    render: (v: number) => <div className="time-cell"><span className="mono">{timeLabel(v)}</span><span className="cell-subtitle">{dateLabel(v)}</span></div> },
  { title: '', key: 'detail', width: 32, render: () => <RightOutlined className="row-chevron" /> },
]

export function CallTable({ calls, loading, onOpen, page, pageSize = 20, total, onPageChange }: {
  calls: CallRow[]; loading: boolean; onOpen: (id: number) => void
  page: number; pageSize?: number; total: number; onPageChange: (p: number) => void
}) {
  return <Table<CallRow>
    className="calls-table" rowKey="id" dataSource={calls} columns={columns} loading={loading}
    scroll={{ x: 1060 }}
    pagination={{ current: page, pageSize, total, showSizeChanger: false, hideOnSinglePage: true,
      onChange: onPageChange,
      showTotal: (t, range) => `第 ${range[0]}–${range[1]} 条，共 ${t} 条` }}
    locale={{ emptyText: <div className="table-empty"><CodeOutlined /><strong>没有匹配的调用</strong><span>试试其他关键词，或调整协议筛选条件。</span></div> }}
    onRow={(row) => ({
      onClick: () => onOpen(row.id), tabIndex: 0, 'aria-label': `查看 ${row.model || row.provider} 调用详情`,
      onKeyDown: (event) => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); onOpen(row.id) } },
    })}
  />
}
