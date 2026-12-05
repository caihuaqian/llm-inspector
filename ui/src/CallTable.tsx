import { Table, Tooltip } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { CodeOutlined, RightOutlined, ToolOutlined } from '@ant-design/icons'
import type { CallRow } from './types'
import { dateLabel, durationLabel, fmtTokens, processLabel, providerInfo, timeLabel } from './display'

export function ProviderBadge({ provider }: { provider: string }) {
  const info = providerInfo(provider)
  return <span className={`provider-badge provider-${info.tone}`}>{info.name}</span>
}

function CallStatus({ call }: { call: CallRow }) {
  if (call.parser_errors) return <span className="call-status warning">解析异常</span>
  if (/incomplete|truncated|error|interrupted/i.test(call.completeness)) {
    return <span className="call-status warning">未完整记录</span>
  }
  if (call.stop_reason === 'tool_use' || call.stop_reason === 'tool_calls') {
    return <span className="call-status tool"><ToolOutlined />工具调用</span>
  }
  if (call.stop_reason && call.stop_reason !== 'unknown') {
    const labels: Record<string, string> = { stop: '已完成', end_turn: '已完成', max_tokens: '达到上限', length: '达到上限' }
    return <span className="call-status">{labels[call.stop_reason] ?? call.stop_reason}</span>
  }
  return <span className="secondary">—</span>
}

const columns: ColumnsType<CallRow> = [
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

export function CallTable({ calls, loading, onOpen }: {
  calls: CallRow[]; loading: boolean; onOpen: (id: number) => void
}) {
  return <Table<CallRow>
    className="calls-table" rowKey="id" dataSource={calls} columns={columns} loading={loading}
    scroll={{ x: 1060 }}
    pagination={{ pageSize: 12, showSizeChanger: false, hideOnSinglePage: true,
      showTotal: (total, range) => `第 ${range[0]}–${range[1]} 条，共 ${total} 条` }}
    locale={{ emptyText: <div className="table-empty"><CodeOutlined /><strong>没有匹配的调用</strong><span>试试其他关键词，或调整协议筛选条件。</span></div> }}
    onRow={(row) => ({
      onClick: () => onOpen(row.id), tabIndex: 0, 'aria-label': `查看 ${row.model || row.provider} 调用详情`,
      onKeyDown: (event) => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); onOpen(row.id) } },
    })}
  />
}
