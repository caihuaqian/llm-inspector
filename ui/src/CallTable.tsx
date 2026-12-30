import { useRef } from 'react'
import { Checkbox, Table, Tooltip } from 'antd'
import type { ColumnsType } from 'antd/es/table'
import { CodeOutlined, RightOutlined, ToolOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import type { CallRow } from './types'
import { dateLabel, durationLabel, fmtTokens, processLabel, providerInfo, stopReasonLabel, timeLabel } from './display'

export function ProviderBadge({ provider }: { provider: string }) {
  const info = providerInfo(provider)
  return <span className={`provider-badge provider-${info.tone}`}>{info.name}</span>
}

function CallStatus({ call }: { call: CallRow }) {
  const { t } = useTranslation()
  if (call.parser_errors) return <Tooltip title={t('calls.parseErrorTip', { count: call.parser_errors })}><span className="call-status warning">{t('calls.parseError')}</span></Tooltip>
  const { label, kind } = stopReasonLabel(call.stop_reason, call.completeness)
  const tip = call.stop_reason ? `${call.stop_reason} · ${call.provider}` : (call.completeness ?? undefined)
  const inner = kind === 'tool'
    ? <span className="call-status tool"><ToolOutlined />{label}</span>
    : kind === 'done'
      ? <span className="call-status">{label}</span>
      : <span className="call-status warning">{label}</span>
  return tip ? <Tooltip title={tip}>{inner}</Tooltip> : inner
}

export function CallTable({
  calls, loading, onOpen, page, pageSize = 20, total, onPageChange,
  allLoadedCalls, selectedIds, onSelectIds,
}: {
  calls: CallRow[]; loading: boolean; onOpen: (id: number) => void
  page: number; pageSize?: number; total: number; onPageChange: (p: number) => void
  allLoadedCalls?: CallRow[]
  selectedIds?: number[]
  onSelectIds?: (ids: number[]) => void
}) {
  const { t } = useTranslation()
  const lastClickedId = useRef<number | null>(null)
  const selectedSet = new Set(selectedIds ?? [])

  const toggleRow = (rowId: number, shiftKey: boolean) => {
    if (!onSelectIds) return
    const pool = allLoadedCalls && allLoadedCalls.length > 0 ? allLoadedCalls : calls
    if (shiftKey && lastClickedId.current !== null && lastClickedId.current !== rowId) {
      const a = pool.findIndex((r) => r.id === lastClickedId.current)
      const b = pool.findIndex((r) => r.id === rowId)
      if (a >= 0 && b >= 0) {
        const [lo, hi] = a < b ? [a, b] : [b, a]
        const next = new Set(selectedSet)
        for (let i = lo; i <= hi; i++) next.add(pool[i].id)
        onSelectIds([...next])
        lastClickedId.current = rowId
        return
      }
    }
    const next = new Set(selectedSet)
    if (next.has(rowId)) next.delete(rowId)
    else next.add(rowId)
    lastClickedId.current = rowId
    onSelectIds([...next])
  }

  const pageAllChecked = calls.length > 0 && calls.every((r) => selectedSet.has(r.id))
  const pageIndeterminate = !pageAllChecked && calls.some((r) => selectedSet.has(r.id))

  const columns: ColumnsType<CallRow> = [
    ...(onSelectIds
      ? [{
          title: (
            <Tooltip title={t('calls.shiftSelectTip')}>
              <Checkbox
                checked={pageAllChecked}
                indeterminate={pageIndeterminate}
                onClick={(e) => e.stopPropagation()}
                onChange={(e) => {
                  const next = new Set(selectedSet)
                  if (e.target.checked) for (const r of calls) next.add(r.id)
                  else for (const r of calls) next.delete(r.id)
                  onSelectIds([...next])
                }}
              />
            </Tooltip>
          ),
          key: 'select',
          width: 40,
          render: (_: unknown, row: CallRow) => (
            <Checkbox
              checked={selectedSet.has(row.id)}
              onClick={(e) => {
                e.stopPropagation()
                toggleRow(row.id, e.shiftKey)
              }}
            />
          ),
        }]
      : []),
    { title: '#', dataIndex: 'id', width: 64, render: (v: number) => <span className="mono secondary" title={t('calls.colIdTitle', { id: v })}>#{v}</span> },
    { title: t('calls.colModelProtocol'), key: 'model', width: 255,
      render: (_, row) => <div className="model-cell"><strong title={row.model}>{row.model || t('common.unidentifiedModel')}</strong>
        <span className="model-protocol"><ProviderBadge provider={row.provider} /><span>{providerInfo(row.provider).protocol}</span></span>
      </div> },
    { title: t('calls.colProcess'), key: 'process', width: 160,
      render: (_, row) => <div className="process-cell"><span className="process-title" title={row.process_name || undefined}>
        <CodeOutlined />{processLabel(row.process_name)}</span><span className="cell-subtitle">{row.pid ? `PID ${row.pid}` : t('calls.noProcess')}</span></div> },
    { title: t('calls.colInput'), dataIndex: 'input_tokens', width: 90, align: 'right', render: (v: number) => <span className="mono" title={v.toLocaleString()}>{v ? fmtTokens(v) : '—'}</span> },
    { title: t('calls.colOutput'), dataIndex: 'output_tokens', width: 85, align: 'right', render: (v: number) => <span className="mono" title={v.toLocaleString()}>{v ? fmtTokens(v) : '—'}</span> },
    { title: t('calls.colCacheRead'), dataIndex: 'cache_read', width: 100, align: 'right', render: (v: number) => <span className="mono secondary" title={v.toLocaleString()}>{v ? fmtTokens(v) : '—'}</span> },
    { title: t('calls.colDuration'), dataIndex: 'duration_ms', width: 85, align: 'right', render: (v: number) => <span className="mono">{durationLabel(v)}</span> },
    { title: t('calls.colStatus'), key: 'status', width: 132,
      render: (_, row) => <Tooltip title={row.stop_reason || row.completeness}><span><CallStatus call={row} /></span></Tooltip> },
    { title: t('calls.colTime'), dataIndex: 'ts_ms', width: 105,
      render: (v: number) => <div className="time-cell"><span className="mono">{timeLabel(v)}</span><span className="cell-subtitle">{dateLabel(v)}</span></div> },
    { title: '', key: 'detail', width: 32, render: () => <RightOutlined className="row-chevron" /> },
  ]
  return <Table<CallRow>
    className="calls-table" rowKey="id" dataSource={calls} columns={columns} loading={loading}
    scroll={{ x: 1060 }}
    pagination={{ current: page, pageSize, total, showSizeChanger: false, hideOnSinglePage: true,
      onChange: onPageChange,
      showTotal: (tot, range) => t('calls.paginationTotal', { start: range[0], end: range[1], total: tot }) }}
    locale={{ emptyText: <div className="table-empty"><CodeOutlined /><strong>{t('calls.emptyTitle')}</strong><span>{t('calls.emptyHint')}</span></div> }}
    onRow={(row) => ({
      onClick: () => onOpen(row.id), tabIndex: 0, 'aria-label': t('calls.rowAria', { name: row.model || row.provider }),
      onKeyDown: (event) => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); onOpen(row.id) } },
    })}
  />
}
