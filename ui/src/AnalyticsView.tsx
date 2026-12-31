import { Fragment, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import {
  Alert, Button, Checkbox, DatePicker, Empty, Input, InputNumber, Modal, Pagination, Segmented, Select, Spin, Switch, Tag, Tooltip, message,
} from 'antd'
import dayjs from 'dayjs'
import {
  ArrowUpOutlined, CompressOutlined, CopyOutlined, EditOutlined, ExportOutlined, EyeOutlined,
  FileTextOutlined, LeftOutlined, MessageOutlined, NodeIndexOutlined,
  PushpinFilled, PushpinOutlined, ReloadOutlined, RightOutlined, SearchOutlined, SwapOutlined, TagOutlined,
  ThunderboltOutlined, ToolOutlined,
} from '@ant-design/icons'
import { useTranslation } from 'react-i18next'
import {
  fetchAnalyticsFacets, fetchAnalyticsNodes, fetchCacheDiff, fetchCallContent, fetchCallSequence,
  fetchContentBlob, fetchSessionAnnotations, fetchSliceAnatomy, putSessionAnnotations,
} from './api'
import type {
  AnalyticsFacets, CacheDiff, CallContent, CallSequence, DeltaItem, HeavyBlob, SequenceBlock,
  SessionAnnotation, SessionAnnotationsStore, SliceAnatomy, TopologyNode,
} from './types'
import {
  alignCallSequences, buildLineDiffChunks, formatBlockTextForDiff, summarizeToolsDiff,
  type AlignedBlockRow, type DiffLinePair,
} from './compareDiffUtils'
import {
  buildAnalyzedSessions, computeSliceMetrics, fmtBytes, generateSliceMarkdownReport,
  humanSpanLabel, nodeTokenAccounting, resolveSessionAnnotation, sessionTimeLabel,
  type AnalyzedSession, type EnrichedTurn, type SliceMetrics, type ZeroCacheReason,
} from './analyticsEngine'
import { durationLabel, fmtTokens, modelLabel, processLabel, timeLabel } from './display'
import { normalizeLocale } from './i18n'
import { civilCN, fmtRangeDay, granLabelCN, type DayAnchor, type Gran } from './RangeFilterBar'

export interface AnalyticsJumpSeed {
  fromId?: number
  toId?: number
  processes?: string[]
  nonce: number
}

type ContentTypeLabelKey =
  | 'content.typeSy'
  | 'content.typeTl'
  | 'content.typeUr'
  | 'content.typeTc'
  | 'content.typeTr'
  | 'content.typeTh'
  | 'content.typeRw'

const TYPE_META: Record<string, { color: string; labelKey: ContentTypeLabelKey }> = {
  sy_: { color: '#b96b3c', labelKey: 'content.typeSy' },
  tl_: { color: '#6b5ca5', labelKey: 'content.typeTl' },
  ur_: { color: '#1d45a8', labelKey: 'content.typeUr' },
  tc_: { color: '#3b7ddd', labelKey: 'content.typeTc' },
  tr_: { color: '#d97706', labelKey: 'content.typeTr' },
  th_: { color: '#8b5cf6', labelKey: 'content.typeTh' },
  rw_: { color: '#64748b', labelKey: 'content.typeRw' },
}

/** 从 /api/call-content/<id> 的 items 提取干净的人类可读提问、思考与回答摘要 */
function parseTurnDigest(content: CallContent | null): {
  prompts: string[]
  thinking: string
  replies: string[]
  tools: string[]
} {
  if (!content) return { prompts: [], thinking: '', replies: [], tools: [] }
  const prompts: string[] = []
  const thinkParts: string[] = []
  const replies: string[] = []
  const tools: string[] = []

  const unwrapText = (raw: string): string => {
    let text = raw
    try {
      const v = JSON.parse(raw)
      if (typeof v === 'string') text = v
      else if (v && typeof v === 'object') {
        text =
          v.text ??
          v.input_text ??
          (typeof v.content === 'string' ? v.content : JSON.stringify(v, null, 2))
      }
    } catch {
      /* keep raw */
    }
    const uOpen = text.indexOf('<USER_REQUEST>')
    if (uOpen >= 0) {
      const innerStart = uOpen + '<USER_REQUEST>'.length
      const uClose = text.indexOf('</USER_REQUEST>', innerStart)
      return (uClose >= 0 ? text.slice(innerStart, uClose) : text.slice(innerStart)).trim()
    }
    if (
      text.trimStart().startsWith('<ADDITIONAL_METADATA>') ||
      text.trimStart().startsWith('<SYSTEM_MESSAGE>') ||
      text.trimStart().startsWith('<environment_context>') ||
      text.trimStart().startsWith('<system-reminder>')
    ) {
      return ''
    }
    return text.trim()
  }

  const extractToolLabel = (it: DeltaItem): string => {
    try {
      const v = JSON.parse(it.content)
      const fn = v.functionCall ?? v.function ?? v
      const name = fn?.name ?? v.name ?? ''
      const args = fn?.args ?? fn?.arguments ?? v.input
      const argStr =
        typeof args === 'string'
          ? args
          : args !== undefined
            ? JSON.stringify(args)
            : ''
      if (name) return argStr ? `${name}(${argStr.slice(0, 120)}${argStr.length > 120 ? '…' : ''})` : name
    } catch {
      /* ignore */
    }
    return it.content.slice(0, 120)
  }

  const deltaItems = content.items.filter((it) => it.source === 'delta')
  const respItems = content.items.filter((it) => it.source === 'response')

  // 当 prev === null（存储快照根，delta 含从首轮起的全部历史块）时，仅提取本轮尾部最新用户输入或紧邻上一跳工具，不把全会话历史堆进单轮摘要
  let lastBoundary = -1
  for (let i = deltaItems.length - 1; i >= 0; i--) {
    const tp = deltaItems[i].type
    if (tp === 'tc_' || tp === 'rs_') {
      lastBoundary = i
      break
    }
  }
  const tailStart = content.prev === null && lastBoundary >= 0 ? lastBoundary : 0
  for (let i = tailStart; i < deltaItems.length; i++) {
    const it = deltaItems[i]
    if (it.type === 'ur_') {
      if (content.prev === null && i < lastBoundary) continue
      const clean = unwrapText(it.content)
      if (clean) prompts.push(clean)
    } else if (it.type === 'tc_') {
      const lbl = extractToolLabel(it)
      if (lbl) tools.push(lbl)
    }
  }
  // 若尾部为纯工具续跑而未附带新 ur_，在快照根场景下不误拼历史首轮提问（外层会自动展示 turn.questionPreview）
  for (const it of respItems) {
    if (it.type === 'th_') {
      const clean = unwrapText(it.content)
      if (clean) thinkParts.push(clean)
    } else if (it.type === 'rs_') {
      const clean = unwrapText(it.content)
      if (clean) replies.push(clean)
    } else if (it.type === 'tc_') {
      const lbl = extractToolLabel(it)
      if (lbl) tools.push(`→ ${lbl}`)
    }
  }
  return {
    prompts: content.prev === null && prompts.length > 1 ? [prompts[prompts.length - 1]] : prompts,
    thinking: thinkParts.join('\n'),
    replies,
    tools,
  }
}

function BlockTextDiffPanel({
  beforeCallId,
  afterCallId,
  beforeBlockId,
  afterBlockId,
  fallbackBefore,
  fallbackAfter,
  loadBlob,
  tall = false,
}: {
  beforeCallId: number | string
  afterCallId: number | string
  beforeBlockId: string
  afterBlockId: string
  fallbackBefore?: string | null
  fallbackAfter?: string | null
  loadBlob: (cid: string) => Promise<string | null>
  tall?: boolean
}) {
  const { t } = useTranslation()
  const [rawPair, setRawPair] = useState<{ b: string; a: string; loading: boolean }>({
    b: fallbackBefore ?? '',
    a: fallbackAfter ?? '',
    loading: true,
  })
  const [mode, setMode] = useState<'focus' | 'full'>('focus')
  const [expandedFolds, setExpandedFolds] = useState<Set<string>>(new Set())

  useEffect(() => {
    let cancelled = false
    setExpandedFolds(new Set())
    setRawPair({ b: fallbackBefore ?? '', a: fallbackAfter ?? '', loading: true })
    Promise.all([loadBlob(beforeBlockId), loadBlob(afterBlockId)]).then(([bTxt, aTxt]) => {
      if (cancelled) return
      setRawPair({
        b: bTxt ?? fallbackBefore ?? '',
        a: aTxt ?? fallbackAfter ?? '',
        loading: false,
      })
    })
    return () => {
      cancelled = true
    }
  }, [beforeBlockId, afterBlockId, fallbackBefore, fallbackAfter, loadBlob])

  const toolSummary = useMemo(
    () => (beforeBlockId.startsWith('tl_') ? summarizeToolsDiff(rawPair.b, rawPair.a) : null),
    [beforeBlockId, rawPair.b, rawPair.a],
  )
  const diffData = useMemo(() => buildLineDiffChunks(rawPair.b, rawPair.a, 3), [rawPair.b, rawPair.a])

  const renderDiffLineRow = (row: DiffLinePair, key: string) => {
    const isSame = row.kind === 'same'
    const hasLeft = row.leftText !== undefined
    const hasRight = row.rightText !== undefined
    const cd = row.charDiff
    return (
      <div key={key} className="adc-line-pair">
        <div className={`adc-cell ${!isSame ? (hasLeft ? 'del' : 'empty') : ''}`}>
          <span className="adc-ln">{row.leftNo ?? ''}</span>
          <span className="adc-code">
            {!hasLeft ? (
              ''
            ) : !isSame && cd ? (
              <>
                {cd.prefix}
                {cd.delMid ? <mark className="adc-char-del">{cd.delMid}</mark> : null}
                {cd.suffix}
              </>
            ) : !isSame && !hasRight ? (
              <mark className="adc-char-del">{row.leftText}</mark>
            ) : (
              row.leftText
            )}
          </span>
        </div>
        <div className={`adc-cell ${!isSame ? (hasRight ? 'add' : 'empty') : ''}`}>
          <span className="adc-ln">{row.rightNo ?? ''}</span>
          <span className="adc-code">
            {!hasRight ? (
              ''
            ) : !isSame && cd ? (
              <>
                {cd.prefix}
                {cd.addMid ? <mark className="adc-char-add">{cd.addMid}</mark> : null}
                {cd.suffix}
              </>
            ) : !isSame && !hasLeft ? (
              <mark className="adc-char-add">{row.rightText}</mark>
            ) : (
              row.rightText
            )}
          </span>
        </div>
      </div>
    )
  }

  return (
    <div className="adc-panel">
      {toolSummary && (
        <div className="adc-tools-summary">
          <strong>
            {t('analytics.diffToolsSummary', {
              before: toolSummary.beforeCount,
              after: toolSummary.afterCount,
            })}
          </strong>
          {toolSummary.added.length > 0 && (
            <Tag color="success" style={{ marginInlineEnd: 0 }}>
              {t('analytics.diffToolsAdded', { names: toolSummary.added.join(', ') })}
            </Tag>
          )}
          {toolSummary.removed.length > 0 && (
            <Tag color="error" style={{ marginInlineEnd: 0 }}>
              {t('analytics.diffToolsRemoved', { names: toolSummary.removed.join(', ') })}
            </Tag>
          )}
          {toolSummary.modified.length > 0 && (
            <Tag color="warning" style={{ marginInlineEnd: 0 }}>
              {t('analytics.diffToolsModified', { names: toolSummary.modified.join(', ') })}
            </Tag>
          )}
          {toolSummary.reordered && (
            <Tag color="purple" style={{ marginInlineEnd: 0 }}>
              {t('analytics.diffToolsReordered')}
            </Tag>
          )}
        </div>
      )}

      <div className="adc-toolbar">
        <span className="mono" style={{ color: '#475569' }}>
          {t('analytics.diffLinesStat', {
            changed: diffData.changedLineCount,
            same: diffData.sameLineCount,
          })}
          {rawPair.loading ? ' · …' : ''}
        </span>
        <Segmented
          size="small"
          value={mode}
          onChange={(v) => setMode(v as 'focus' | 'full')}
          options={[
            { label: t('analytics.diffModeFocus'), value: 'focus' },
            { label: t('analytics.diffModeFull'), value: 'full' },
          ]}
        />
      </div>

      <div className="adc-col-heads mono">
        <div>
          − {t('analytics.diffBefore', { id: beforeCallId })} · {beforeBlockId.slice(0, 16)}
        </div>
        <div>
          + {t('analytics.diffAfter', { id: afterCallId })} · {afterBlockId.slice(0, 16)}
        </div>
      </div>

      <div className={`adc-scroll ${tall ? 'tall' : ''}`}>
        {mode === 'full'
          ? diffData.pairs.map((r, i) => renderDiffLineRow(r, `full-${i}`))
          : diffData.chunks.map((ch) => {
              if (ch.kind === 'row') {
                return renderDiffLineRow(ch.row, ch.key)
              }
              if (expandedFolds.has(ch.key)) {
                return (
                  <Fragment key={ch.key}>
                    {ch.rows.map((r, idx) => renderDiffLineRow(r, `${ch.key}-${idx}`))}
                  </Fragment>
                )
              }
              return (
                <button
                  key={ch.key}
                  type="button"
                  className="adc-fold-row mono"
                  onClick={() =>
                    setExpandedFolds((prev) => {
                      const next = new Set(prev)
                      next.add(ch.key)
                      return next
                    })
                  }
                >
                  {t('analytics.diffFoldedLines', {
                    count: ch.count,
                    ls: ch.leftStart,
                    le: ch.leftEnd,
                    rs: ch.rightStart,
                    re: ch.rightEnd,
                  })}
                </button>
              )
            })}
      </div>
    </div>
  )
}

function CompareAlignedSequencePanel({
  leftTurn,
  rightTurn,
  leftSeq,
  rightSeq,
  loadBlob,
  onOpenCall,
  onPreviewBlock,
}: {
  leftTurn: EnrichedTurn
  rightTurn: EnrichedTurn
  leftSeq: CallSequence
  rightSeq: CallSequence
  loadBlob: (cid: string) => Promise<string | null>
  onOpenCall: (id: number) => void
  onPreviewBlock: (blk: SequenceBlock, callId: number) => void
}) {
  const { t } = useTranslation()
  const [seqMode, setSeqMode] = useState<'fold' | 'all' | 'diff'>('fold')
  const [expandedGroups, setExpandedGroups] = useState<Set<string>>(new Set())
  const [openDiffKeys, setOpenDiffKeys] = useState<Set<string>>(new Set())

  useEffect(() => {
    setExpandedGroups(new Set())
    setOpenDiffKeys(new Set())
  }, [leftSeq.id, rightSeq.id])

  const alignment = useMemo(() => alignCallSequences(leftSeq, rightSeq), [leftSeq, rightSeq])
  const fmtPct = (v: number | null) => (v === null ? '—' : `${(v * 100).toFixed(1)}%`)

  const renderBlockCard = (
    blk: SequenceBlock,
    callId: number,
    variant: 'same' | 'modified' | 'removed' | 'added',
    extraAction?: ReactNode,
  ) => {
    const meta = TYPE_META[blk.block_type] ?? TYPE_META.rw_
    return (
      <div className={`acs-blk ${variant}`}>
        <div className="acs-blk-head">
          <span className="acs-blk-idx mono">
            {blk.source === 'response' ? `R#${blk.index}` : `#${blk.index}`}
          </span>
          <Tag color={meta.color} style={{ marginInlineEnd: 0 }}>
            {t(meta.labelKey)}
          </Tag>
          {variant === 'modified' && (
            <Tag color="warning" style={{ marginInlineEnd: 0 }}>
              {t('analytics.seqTagModified')}
            </Tag>
          )}
          {variant === 'removed' && (
            <Tag color="error" style={{ marginInlineEnd: 0 }}>
              {t('analytics.seqTagRemoved')}
            </Tag>
          )}
          {variant === 'added' && (
            <Tag color="success" style={{ marginInlineEnd: 0 }}>
              {t('analytics.seqTagAdded')}
            </Tag>
          )}
          <span className="acs-blk-lbl" title={blk.label}>
            {blk.label}
          </span>
          <span className="acs-blk-meta mono">
            <span>{fmtBytes(blk.bytes)}</span>
            {extraAction}
            <Button
              size="small"
              type="link"
              icon={<EyeOutlined />}
              style={{ paddingInline: 3, height: 20 }}
              onClick={() => onPreviewBlock(blk, callId)}
            >
              {t('analytics.seqViewFullBlock')}
            </Button>
          </span>
        </div>
        {blk.preview && <pre className="acs-blk-pre">{blk.preview}</pre>}
      </div>
    )
  }

  const renderAlignedRow = (row: AlignedBlockRow) => {
    if (row.kind === 'same') {
      const delta = row.right.index - row.left.index
      return (
        <div key={row.key} className="acs-pair-row">
          {renderBlockCard(row.left, leftTurn.node.id, 'same')}
          {renderBlockCard(
            row.right,
            rightTurn.node.id,
            'same',
            delta !== 0 ? (
              <Tag color="orange" style={{ marginInlineEnd: 0 }}>
                {delta > 0 ? `+${delta}` : String(delta)}
              </Tag>
            ) : undefined,
          )}
        </div>
      )
    }
    if (row.kind === 'modified') {
      const isOpen = openDiffKeys.has(row.key)
      const toggleBtn = (
        <Button
          size="small"
          type={isOpen ? 'default' : 'primary'}
          ghost={!isOpen}
          style={{ height: 20, fontSize: 11.5, paddingInline: 6 }}
          onClick={() =>
            setOpenDiffKeys((prev) => {
              const next = new Set(prev)
              if (next.has(row.key)) next.delete(row.key)
              else next.add(row.key)
              return next
            })
          }
        >
          {isOpen ? t('analytics.seqHideDiff') : t('analytics.seqInspectDiff')}
        </Button>
      )
      return (
        <div key={row.key} className="acs-pair-wrap">
          <div className="acs-pair-row">
            {renderBlockCard(row.left, leftTurn.node.id, 'modified')}
            {renderBlockCard(row.right, rightTurn.node.id, 'modified', toggleBtn)}
          </div>
          {isOpen && (
            <BlockTextDiffPanel
              beforeCallId={leftTurn.node.id}
              afterCallId={rightTurn.node.id}
              beforeBlockId={row.left.content_id}
              afterBlockId={row.right.content_id}
              fallbackBefore={row.left.preview}
              fallbackAfter={row.right.preview}
              loadBlob={loadBlob}
              tall
            />
          )}
        </div>
      )
    }
    if (row.kind === 'removed') {
      return (
        <div key={row.key} className="acs-pair-row">
          {renderBlockCard(row.left, leftTurn.node.id, 'removed')}
          <div className="acs-blk-empty">− {t('analytics.seqMissingRight')}</div>
        </div>
      )
    }
    return (
      <div key={row.key} className="acs-pair-row">
        <div className="acs-blk-empty">+ {t('analytics.seqMissingLeft')}</div>
        {renderBlockCard(row.right, rightTurn.node.id, 'added')}
      </div>
    )
  }

  return (
    <div className="acs-wrap">
      <div className="acs-turn-heads mono">
        {[leftTurn, rightTurn].map((turn) => (
          <div key={turn.node.id} className="acs-turn-card">
            <strong>
              {turn.turnIndex > 0 ? `T${turn.turnIndex}` : '•'} · #{turn.node.id}
            </strong>
            <span>{timeLabel(turn.node.ts_ms)}</span>
            {turn.gapFromPrevMs !== null && turn.gapFromPrevMs >= 2_000 && (
              <Tag color={turn.gapFromPrevMs >= 300_000 ? 'orange' : 'default'} style={{ marginInlineEnd: 0 }}>
                +{humanSpanLabel(turn.gapFromPrevMs)}
              </Tag>
            )}
            <span>In {fmtTokens(turn.totalInput)}</span>
            <span>Hit {fmtPct(turn.hitRate)}</span>
            <span>{durationLabel(turn.node.duration_ms)}</span>
            <Button
              size="small"
              type="link"
              style={{ marginLeft: 'auto', paddingInline: 4 }}
              onClick={() => onOpenCall(turn.node.id)}
            >
              #{turn.node.id} ↗
            </Button>
          </div>
        ))}
      </div>

      {alignment && (
        <>
          <div className="acs-toolbar">
            <div className="acs-stats">
              <span>
                {t('analytics.seqReqHeader', {
                  leftCount: leftSeq.request_blocks.length,
                  rightCount: rightSeq.request_blocks.length,
                })}
              </span>
              <Tag style={{ marginInlineEnd: 0 }}>
                {t('analytics.seqStatSame', { count: alignment.sameCount })}
                {alignment.shiftedSameCount > 0
                  ? ` (${t('analytics.seqStatShifted', { count: alignment.shiftedSameCount })})`
                  : ''}
              </Tag>
              {alignment.modifiedCount > 0 && (
                <Tag color="warning" style={{ marginInlineEnd: 0 }}>
                  {t('analytics.seqStatModified', { count: alignment.modifiedCount })}
                </Tag>
              )}
              {alignment.removedCount > 0 && (
                <Tag color="error" style={{ marginInlineEnd: 0 }}>
                  {t('analytics.seqStatRemoved', { count: alignment.removedCount })}
                </Tag>
              )}
              {alignment.addedCount > 0 && (
                <Tag color="success" style={{ marginInlineEnd: 0 }}>
                  {t('analytics.seqStatAdded', { count: alignment.addedCount })}
                </Tag>
              )}
            </div>
            <Segmented
              size="small"
              value={seqMode}
              onChange={(v) => setSeqMode(v as 'fold' | 'all' | 'diff')}
              options={[
                { label: t('analytics.seqViewFoldSame'), value: 'fold' },
                { label: t('analytics.seqViewAll'), value: 'all' },
                { label: t('analytics.seqViewOnlyDiff'), value: 'diff' },
              ]}
            />
          </div>

          <div className="acs-list">
            {seqMode === 'all'
              ? alignment.rows.map((r) => renderAlignedRow(r))
              : seqMode === 'diff'
                ? alignment.rows.filter((r) => r.kind !== 'same').map((r) => renderAlignedRow(r))
                : alignment.foldedChunks.map((ch) => {
                    if (ch.kind === 'item') return renderAlignedRow(ch.row)
                    const isExp = expandedGroups.has(ch.key)
                    const deltaStr = ch.indexDelta > 0 ? `+${ch.indexDelta}` : String(ch.indexDelta)
                    return (
                      <Fragment key={ch.key}>
                        <div
                          className="acs-fold-bar mono"
                          onClick={() =>
                            setExpandedGroups((prev) => {
                              const next = new Set(prev)
                              if (next.has(ch.key)) next.delete(ch.key)
                              else next.add(ch.key)
                              return next
                            })
                          }
                        >
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                            <span>
                              {t('analytics.seqFoldedBlocks', {
                                count: ch.rows.length,
                                ls: ch.leftRange[0],
                                le: ch.leftRange[1],
                                rs: ch.rightRange[0],
                                re: ch.rightRange[1],
                                types: ch.typeSummary,
                              })}
                            </span>
                            {ch.indexDelta !== 0 && (
                              <Tag color="orange" style={{ marginInlineEnd: 0 }}>
                                {t('analytics.seqShiftedBadge', { delta: deltaStr })}
                              </Tag>
                            )}
                          </span>
                          <span style={{ color: '#2563eb', fontWeight: 600 }}>
                            {isExp ? t('analytics.seqClickCollapse') : t('analytics.seqClickExpand')}
                          </span>
                        </div>
                        {isExp && ch.rows.map((r) => renderAlignedRow(r))}
                      </Fragment>
                    )
                  })}
          </div>
        </>
      )}

      <div className="acs-resp-box">
        <div className="acs-resp-head">
          <ToolOutlined />
          <span>
            {t('analytics.seqRespHeader', {
              leftCount: leftSeq.response_blocks.length,
              rightCount: rightSeq.response_blocks.length,
            })}
          </span>
        </div>
        <div className="acs-pair-row">
          <div style={{ display: 'flex', flexDirection: 'column', gap: 6, minWidth: 0 }}>
            {leftSeq.response_blocks.length > 0 ? (
              leftSeq.response_blocks.map((blk) =>
                renderBlockCard(blk, leftTurn.node.id, 'same'),
              )
            ) : (
              <div className="acs-blk-empty">{t('analytics.turnNoContent')}</div>
            )}
          </div>
          <div style={{ display: 'flex', flexDirection: 'column', gap: 6, minWidth: 0 }}>
            {rightSeq.response_blocks.length > 0 ? (
              rightSeq.response_blocks.map((blk) =>
                renderBlockCard(blk, rightTurn.node.id, 'same'),
              )
            ) : (
              <div className="acs-blk-empty">{t('analytics.turnNoContent')}</div>
            )}
          </div>
        </div>
      </div>
    </div>
  )
}

export function AnalyticsView({
  gran,
  onGranChange,
  anchor,
  onGotoDay,
  range,
  refreshKey,
  jumpSeed,
  onOpenCall,
}: {
  gran: Gran
  onGranChange: (g: Gran) => void
  anchor: DayAnchor
  onGotoDay: (y: number, m: number, d: number) => void
  range: [number, number]
  refreshKey: number
  jumpSeed: AnalyticsJumpSeed | null
  onOpenCall: (id: number) => void
}) {
  const { t, i18n } = useTranslation()
  const locale = normalizeLocale(i18n.resolvedLanguage ?? i18n.language)
  const today = useMemo(() => civilCN(Date.now()), [])
  const isTodayAnchor = anchor.y === today.y && anchor.m === today.m && anchor.d === today.d

  const [scopeMode, setScopeMode] = useState<'range' | 'id'>(() =>
    jumpSeed?.fromId !== undefined || jumpSeed?.toId !== undefined ? 'id' : 'range',
  )
  const [fromIdInput, setFromIdInput] = useState<number | null>(() => jumpSeed?.fromId ?? null)
  const [toIdInput, setToIdInput] = useState<number | null>(() => jumpSeed?.toId ?? null)
  const [appliedIdBounds, setAppliedIdBounds] = useState<{ fromId?: number; toId?: number }>(() => ({
    fromId: jumpSeed?.fromId,
    toId: jumpSeed?.toId,
  }))
  const [selectedProcesses, setSelectedProcesses] = useState<string[]>(() => jumpSeed?.processes ?? [])
  const [selectedModels, setSelectedModels] = useState<string[]>([])
  const [includeSidecars, setIncludeSidecars] = useState(true)

  useEffect(() => {
    if (!jumpSeed) return
    if (jumpSeed.fromId !== undefined || jumpSeed.toId !== undefined) {
      setScopeMode('id')
      setFromIdInput(jumpSeed.fromId ?? null)
      setToIdInput(jumpSeed.toId ?? null)
      setAppliedIdBounds({ fromId: jumpSeed.fromId, toId: jumpSeed.toId })
      setActiveSessionId('__all__')
    }
    if (jumpSeed.processes && jumpSeed.processes.length > 0) {
      setSelectedProcesses(jumpSeed.processes)
    }
  }, [jumpSeed])

  const [nodes, setNodes] = useState<TopologyNode[]>([])
  const [facets, setFacets] = useState<AnalyticsFacets | null>(null)
  const [fallbackMode, setFallbackMode] = useState(false)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  const [activeSessionId, setActiveSessionId] = useState<string>('')
  const [activeChildId, setActiveChildId] = useState<string | null>(null)
  const [rollupTreeMetrics, setRollupTreeMetrics] = useState<boolean>(false)
  const [brush, setBrush] = useState<[number, number] | null>(null)
  const [dragStart, setDragStart] = useState<number | null>(null)
  const [dragStartX, setDragStartX] = useState<number>(0)
  const [dragCurr, setDragCurr] = useState<number | null>(null)
  const [isDraggingBrush, setIsDraggingBrush] = useState(false)
  const [hoverIdx, setHoverIdx] = useState<number | null>(null)

  const [pinnedSliceA, setPinnedSliceA] = useState<SliceMetrics | null>(null)

  // 147 号：会话置顶、自定义名称/标签、自动标题口径（最近提问 vs 首条提问）、搜索与单轮折叠
  const [annStore, setAnnStore] = useState<SessionAnnotationsStore>({
    title_mode: 'last',
    hide_single_turn: true,
    sessions: {},
  })
  const [sessionSearch, setSessionSearch] = useState('')
  const [sessionSort, setSessionSort] = useState<'recent' | 'tokens' | 'turns'>('recent')
  const [sessionQuickFilter, setSessionQuickFilter] = useState<'all' | 'long' | 'subagent' | 'compact' | 'pinned'>('all')
  const filterTopRef = useRef<HTMLElement | null>(null)
  const sessionListScrollRef = useRef<HTMLDivElement | null>(null)
  const [editingSession, setEditingSession] = useState<{
    session: AnalyzedSession
    key: string
    label: string
    tags: string[]
    pinned: boolean
  } | null>(null)

  useEffect(() => {
    fetchSessionAnnotations().then(setAnnStore).catch(() => { /* ignore */ })
  }, [])

  const saveAnnStore = useCallback((next: SessionAnnotationsStore) => {
    setAnnStore(next)
    void putSessionAnnotations(next)
  }, [])

  // 轮次明细表筛选与分页 + 双轮勾选对比
  const [turnTab, setTurnTab] = useState<'all' | 'zero' | 'questions' | 'branches' | 'sidecars' | 'compacts'>('all')
  const pendingTabRef = useRef<'all' | 'zero' | 'questions' | 'branches' | 'sidecars' | 'compacts' | null>(null)
  const turnsPanelRef = useRef<HTMLElement | null>(null)
  const [turnPage, setTurnPage] = useState(1)
  const [compareIds, setCompareIds] = useState<number[]>([])
  const [compareActive, setCompareActive] = useState(false)

  // L2 按需解剖 & 单轮/双轮内容缓存与缓存首变块诊断
  const [anatomy, setAnatomy] = useState<SliceAnatomy | null>(null)
  const [anatomyLoading, setAnatomyLoading] = useState(false)
  const [inspectedCallId, setInspectedCallId] = useState<number | null>(null)
  const [cacheDiff, setCacheDiff] = useState<CacheDiff | null>(null)
  const [diffLoading, setDiffLoading] = useState(false)

  const contentCacheRef = useRef<Map<number, CallContent>>(new Map())
  const sequenceCacheRef = useRef<Map<number, CallSequence>>(new Map())
  const blobTextCacheRef = useRef<Map<string, string>>(new Map())
  const [inspectedContent, setInspectedContent] = useState<CallContent | null>(null)
  const [compareLeftContent, setCompareLeftContent] = useState<CallContent | null>(null)
  const [compareRightSeq, setCompareRightSeq] = useState<CallSequence | null>(null)
  const [compareLeftSeq, setCompareLeftSeq] = useState<CallSequence | null>(null)
  const [contentLoading, setContentLoading] = useState(false)
  const inspectorRef = useRef<HTMLElement | null>(null)

  const [previewBlob, setPreviewBlob] = useState<{ blob: HeavyBlob; text: string; loading: boolean } | null>(null)

  const loadBlobCached = useCallback(async (cid: string): Promise<string | null> => {
    const hit = blobTextCacheRef.current.get(cid)
    if (hit !== undefined) return hit
    try {
      const txt = await fetchContentBlob(cid)
      blobTextCacheRef.current.set(cid, txt)
      return txt
    } catch {
      return null
    }
  }, [])

  const loadCallSequenceCached = useCallback(async (id: number): Promise<CallSequence | null> => {
    const hit = sequenceCacheRef.current.get(id)
    if (hit) return hit
    try {
      const seq = await fetchCallSequence(id)
      if (seq) sequenceCacheRef.current.set(id, seq)
      return seq
    } catch {
      return null
    }
  }, [])

  const loadCallContentCached = useCallback(async (id: number): Promise<CallContent | null> => {
    const hit = contentCacheRef.current.get(id)
    if (hit) return hit
    try {
      const res = await fetchCallContent(id)
      contentCacheRef.current.set(id, res)
      return res
    } catch {
      return null
    }
  }, [])

  const loadData = useCallback(async () => {
    setLoading(true)
    setError('')
    try {
      const query =
        scopeMode === 'id'
          ? {
              from_id: appliedIdBounds.fromId,
              to_id: appliedIdBounds.toId,
              processes: selectedProcesses,
              models: selectedModels,
            }
          : {
              from_ms: range[0],
              to_ms: range[1],
              processes: selectedProcesses,
              models: selectedModels,
            }
      const [res, fc] = await Promise.all([
        fetchAnalyticsNodes(3000, query),
        fetchAnalyticsFacets(
          scopeMode === 'range' ? range[0] : undefined,
          scopeMode === 'range' ? range[1] : undefined,
        ).catch(() => null),
      ])
      setNodes(res.nodes)
      setFallbackMode(res.fallback)
      if (fc) setFacets(fc)
    } catch {
      setError(t('calls.readError'))
    } finally {
      setLoading(false)
    }
  }, [scopeMode, appliedIdBounds, range, selectedProcesses, selectedModels, t])

  useEffect(() => {
    void loadData()
  }, [loadData, refreshKey])

  const sessions = useMemo(
    () => buildAnalyzedSessions(nodes, fallbackMode),
    [nodes, fallbackMode],
  )

  const titleMode = annStore.title_mode === 'first' ? 'first' : 'last'
  const hideSingleTurn = annStore.hide_single_turn ?? true

  // 绑定每个会话的持久化注解，并将置顶会话固定排在最前
  const annotatedSessions = useMemo(() => {
    return sessions
      .map((s) => {
        const { key, ann } = resolveSessionAnnotation(s, annStore)
        return {
          session: s,
          annKey: key,
          ann,
          pinned: Boolean(ann?.pinned),
          customLabel: ann?.label?.trim() || '',
          tags: ann?.tags ?? [],
        }
      })
      .sort((a, b) => {
        if (a.pinned !== b.pinned) return a.pinned ? -1 : 1
        return b.session.endTsMs - a.session.endTsMs || b.session.maxCallId - a.session.maxCallId
      })
  }, [sessions, annStore])

  const pinnedTotalCount = useMemo(
    () => annotatedSessions.filter((x) => x.pinned).length,
    [annotatedSessions],
  )

  const hasMultiTurnSession = useMemo(
    () =>
      annotatedSessions.some(
        (x) => x.session.mainTurns.length >= 2 && !x.session.isAutomatedHelper,
      ),
    [annotatedSessions],
  )

  const quickFilterCounts = useMemo(() => {
    let longCnt = 0
    let subCnt = 0
    let cmpCnt = 0
    for (const x of annotatedSessions) {
      const s = x.session
      if (s.mainTurns.length >= 10) longCnt += 1
      if (s.childSessions.length > 0) subCnt += 1
      if (s.compacts.length > 0) cmpCnt += 1
    }
    return { longCnt, subCnt, cmpCnt }
  }, [annotatedSessions])

  const { visibleSessions, foldedSingleCount } = useMemo(() => {
    const q = sessionSearch.trim().toLowerCase()
    let folded = 0
    const out = annotatedSessions.filter((item) => {
      const { session: s, pinned, customLabel, tags } = item
      if (sessionQuickFilter === 'pinned' && !pinned) return false
      if (sessionQuickFilter === 'long' && s.mainTurns.length < 10) return false
      if (sessionQuickFilter === 'subagent' && s.childSessions.length === 0) return false
      if (sessionQuickFilter === 'compact' && s.compacts.length === 0) return false
      if (q) {
        const hay = [
          customLabel,
          tags.join(' '),
          s.allPromptsSearchText,
          processLabel(s.processName),
          s.processName ?? '',
          s.primaryModel,
          String(s.pid ?? ''),
          `#${s.minCallId}`,
          `#${s.maxCallId}`,
          String(s.minCallId),
          String(s.maxCallId),
        ]
          .join(' ')
          .toLowerCase()
        return hay.includes(q)
      }
      // 无搜索词与专项快筛时：若开启折叠短杂项且存在真实多轮主会话，隐藏未置顶、无自定义标签的单轮及自动命令分类短会话
      if (
        sessionQuickFilter === 'all' &&
        hideSingleTurn &&
        hasMultiTurnSession &&
        (s.mainTurns.length <= 1 || s.isAutomatedHelper) &&
        !pinned &&
        !customLabel &&
        tags.length === 0 &&
        activeSessionId !== s.id
      ) {
        folded += 1
        return false
      }
      return true
    })
    return { visibleSessions: out, foldedSingleCount: folded }
  }, [
    annotatedSessions,
    sessionSearch,
    sessionQuickFilter,
    hideSingleTurn,
    hasMultiTurnSession,
    activeSessionId,
  ])

  const groupedVisibleSessions = useMemo(() => {
    type Item = (typeof visibleSessions)[number]
    if (sessionSort === 'tokens') {
      const sorted = [...visibleSessions].sort(
        (a, b) =>
          b.session.treeTotalInputTokens +
          b.session.treeTotalOutputTokens -
          (a.session.treeTotalInputTokens + a.session.treeTotalOutputTokens),
      )
      return [{ key: 'by_tokens', title: t('analytics.grpByTokens'), items: sorted, ranked: true }]
    }
    if (sessionSort === 'turns') {
      const sorted = [...visibleSessions].sort(
        (a, b) => b.session.mainTurns.length - a.session.mainTurns.length || b.session.endTsMs - a.session.endTsMs,
      )
      return [{ key: 'by_turns', title: t('analytics.grpByTurns'), items: sorted, ranked: true }]
    }

    const now = new Date()
    const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime()
    const yesterdayStart = todayStart - 24 * 3600 * 1000
    const weekStart = todayStart - 7 * 24 * 3600 * 1000

    const pinnedBucket: Item[] = []
    const todayBucket: Item[] = []
    const yesterdayBucket: Item[] = []
    const weekBucket: Item[] = []
    const olderBucket: Item[] = []

    for (const it of visibleSessions) {
      if (it.pinned) pinnedBucket.push(it)
      else if (it.session.endTsMs >= todayStart) todayBucket.push(it)
      else if (it.session.endTsMs >= yesterdayStart) yesterdayBucket.push(it)
      else if (it.session.endTsMs >= weekStart) weekBucket.push(it)
      else olderBucket.push(it)
    }

    const groups: { key: string; title: string; items: Item[]; ranked: boolean }[] = []
    if (pinnedBucket.length > 0) groups.push({ key: 'pinned', title: t('analytics.grpPinned'), items: pinnedBucket, ranked: false })
    if (todayBucket.length > 0) groups.push({ key: 'today', title: t('analytics.grpToday'), items: todayBucket, ranked: false })
    if (yesterdayBucket.length > 0) groups.push({ key: 'yesterday', title: t('analytics.grpYesterday'), items: yesterdayBucket, ranked: false })
    if (weekBucket.length > 0) groups.push({ key: 'week', title: t('analytics.grpWeek'), items: weekBucket, ranked: false })
    if (olderBucket.length > 0) groups.push({ key: 'older', title: t('analytics.grpOlder'), items: olderBucket, ranked: false })
    return groups
  }, [visibleSessions, sessionSort, t])

  const togglePinSession = (item: (typeof annotatedSessions)[number]) => {
    const { session: s, annKey, ann, pinned } = item
    const nextEntry: SessionAnnotation = {
      ...ann,
      pinned: !pinned,
      session_ref: s.sessionRef,
      anchor_ids: [s.minCallId, s.maxCallId],
      updated_at: Date.now(),
    }
    saveAnnStore({
      ...annStore,
      sessions: {
        ...annStore.sessions,
        [annKey]: nextEntry,
      },
    })
  }

  const openEditSessionModal = (item: (typeof annotatedSessions)[number]) => {
    setEditingSession({
      session: item.session,
      key: item.annKey,
      label: item.customLabel,
      tags: [...item.tags],
      pinned: item.pinned,
    })
  }

  const commitEditSession = () => {
    if (!editingSession) return
    const { session: s, key, label, tags, pinned } = editingSession
    const cleanLabel = label.trim()
    const cleanTags = tags.map((t) => t.trim()).filter(Boolean)
    const nextSessions = { ...annStore.sessions }
    if (!pinned && !cleanLabel && cleanTags.length === 0) {
      delete nextSessions[key]
    } else {
      nextSessions[key] = {
        pinned,
        label: cleanLabel || undefined,
        tags: cleanTags.length > 0 ? cleanTags : undefined,
        session_ref: s.sessionRef,
        anchor_ids: [s.minCallId, s.maxCallId],
        updated_at: Date.now(),
      }
    }
    saveAnnStore({ ...annStore, sessions: nextSessions })
    setEditingSession(null)
  }

  const allKnownTags = useMemo(() => {
    const presets =
      locale === 'zh-CN'
        ? ['重点', '排查', '开发', '压测', '待复盘', '成本高', '缓存异常']
        : ['Starred', 'Debug', 'Dev', 'Benchmark', 'Review', 'High-Cost', 'Cache-Issue']
    const set = new Set<string>(presets)
    for (const v of Object.values(annStore.sessions ?? {})) {
      for (const tg of v.tags ?? []) set.add(tg)
    }
    return [...set].map((x) => ({ value: x, label: x }))
  }, [annStore.sessions, locale])

  useEffect(() => {
    if (annotatedSessions.length === 0) return
    if (activeSessionId === '__all__') return
    if (!activeSessionId || !annotatedSessions.some((x) => x.session.id === activeSessionId)) {
      const firstPinned = annotatedSessions.find((x) => x.pinned)
      const firstRealWithPrompt = annotatedSessions.find(
        (x) =>
          x.session.mainTurns.length >= 2 &&
          !x.session.isAutomatedHelper &&
          Boolean(x.session.firstPrompt),
      )
      const firstRealMulti = annotatedSessions.find(
        (x) => x.session.mainTurns.length >= 2 && !x.session.isAutomatedHelper,
      )
      const firstMulti = annotatedSessions.find((x) => x.session.mainTurns.length >= 2)
      setActiveSessionId(
        scopeMode === 'id' && annotatedSessions.length > 1
          ? '__all__'
          : (firstPinned?.session.id ??
              firstRealWithPrompt?.session.id ??
              firstRealMulti?.session.id ??
              firstMulti?.session.id ??
              annotatedSessions[0].session.id),
      )
    }
  }, [annotatedSessions, activeSessionId, scopeMode])

  const jumpToSessionTab = useCallback(
    (
      sessionId: string,
      tab: 'all' | 'zero' | 'questions' | 'branches' | 'sidecars' | 'compacts',
    ) => {
      pendingTabRef.current = tab
      setActiveChildId(null)
      setActiveSessionId(sessionId)
      setTurnTab(tab)
      setTurnPage(1)
      setTimeout(() => {
        turnsPanelRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' })
      }, 60)
    },
    [],
  )

  useEffect(() => {
    setActiveChildId(null)
  }, [activeSessionId, nodes])

  useEffect(() => {
    setBrush(null)
    setDragStart(null)
    setDragCurr(null)
    setIsDraggingBrush(false)
    setTurnPage(1)
    const nextTab = pendingTabRef.current ?? 'all'
    pendingTabRef.current = null
    setTurnTab(nextTab)
    setCompareIds([])
    setCompareActive(false)
  }, [activeSessionId, activeChildId, nodes])

  const activeRootSession: AnalyzedSession | null = useMemo(() => {
    if (activeSessionId === '__all__') return null
    return sessions.find((s) => s.id === activeSessionId) ?? sessions[0] ?? null
  }, [sessions, activeSessionId])

  const activeAnnotatedItem = useMemo(() => {
    if (!activeRootSession) return null
    return annotatedSessions.find((x) => x.session.id === activeRootSession.id) ?? null
  }, [annotatedSessions, activeRootSession])

  const scrollToSessionList = useCallback(() => {
    filterTopRef.current?.scrollIntoView({ behavior: 'smooth', block: 'start' })
    setTimeout(() => {
      const box = sessionListScrollRef.current
      const activeEl = box?.querySelector('.asl-row.active') as HTMLElement | null
      if (box && activeEl) {
        const targetTop = Math.max(0, activeEl.offsetTop - box.clientHeight / 2 + activeEl.clientHeight / 2)
        box.scrollTo({ top: targetTop, behavior: 'smooth' })
      }
    }, 120)
  }, [])

  const activeSession: AnalyzedSession | null = useMemo(() => {
    if (!activeRootSession) return null
    if (activeChildId) {
      const hit = activeRootSession.childSessions.find((c) => c.id === activeChildId)
      if (hit) return hit
    }
    return activeRootSession
  }, [activeRootSession, activeChildId])

  const { mainTurns, branchTurns, sidecarTurns, activeCompacts, activePhases } = useMemo(() => {
    if (activeSession) {
      return {
        mainTurns: activeSession.mainTurns,
        branchTurns: activeSession.branchTurns,
        sidecarTurns: activeSession.sidecarTurns,
        activeCompacts: activeSession.compacts,
        activePhases: activeSession.phases,
      }
    }
    const ascNodes = [...nodes].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id)
    const sidecarIdSet = new Set<number>()
    const branchLookup = new Map<number, EnrichedTurn>()
    const turnLookup = new Map<number, EnrichedTurn>()
    const visitSess = (s: AnalyzedSession) => {
      for (const sc of s.sidecarTurns) sidecarIdSet.add(sc.node.id)
      for (const bt of s.branchTurns) branchLookup.set(bt.node.id, bt)
      for (const mt of s.mainTurns) turnLookup.set(mt.node.id, mt)
      for (const ch of s.childSessions) visitSess(ch)
    }
    for (const s of sessions) visitSess(s)
    const allCompacts = sessions.flatMap((s) => [
      ...s.compacts,
      ...s.childSessions.flatMap((c) => c.compacts),
    ])

    const mTurns: EnrichedTurn[] = []
    const bTurns: EnrichedTurn[] = []
    const sTurns: EnrichedTurn[] = []
    let idx = 0
    for (const n of ascNodes) {
      const acct = nodeTokenAccounting(n)
      if (sidecarIdSet.has(n.id)) {
        sTurns.push({
          node: n,
          turnIndex: 0,
          epoch: 1,
          role: 'sidecar',
          totalInput: acct.totalInput,
          uncachedInput: acct.uncachedInput,
          hitRate: acct.hitRate,
          gapFromPrevMs: null,
          questionIndex: 0,
          questionPreview: n.user_preview ?? null,
          forkCount: 0,
          isCompactAfter: false,
          isCacheCliff: false,
          isZeroOrCliff: false,
          zeroReason: null,
          prevHitRate: null,
        })
      } else if (branchLookup.has(n.id)) {
        bTurns.push(branchLookup.get(n.id)!)
      } else {
        idx += 1
        const orig = turnLookup.get(n.id)
        mTurns.push({
          node: n,
          turnIndex: idx,
          epoch: orig?.epoch ?? 1,
          role: 'main',
          spawnedChildIds: orig?.spawnedChildIds,
          totalInput: acct.totalInput,
          uncachedInput: acct.uncachedInput,
          hitRate: acct.hitRate,
          gapFromPrevMs: orig?.gapFromPrevMs ?? null,
          questionIndex: orig?.questionIndex ?? 1,
          questionPreview: orig?.questionPreview ?? n.user_preview ?? null,
          forkCount: orig?.forkCount ?? 0,
          isCompactAfter: orig?.isCompactAfter ?? false,
          isCacheCliff: orig?.isCacheCliff ?? false,
          isZeroOrCliff: orig?.isZeroOrCliff ?? (acct.totalInput >= 2_000 && acct.cacheRead === 0),
          zeroReason: orig?.zeroReason ?? (acct.cacheRead === 0 ? 'cold_start' : null),
          prevHitRate: orig?.prevHitRate ?? null,
        })
      }
    }
    return {
      mainTurns: mTurns,
      branchTurns: bTurns,
      sidecarTurns: sTurns,
      activeCompacts: allCompacts,
      activePhases: [],
    }
  }, [activeSession, nodes, sessions])

  const liveBrush: [number, number] | null = useMemo(() => {
    if (mainTurns.length === 0) return null
    if (isDraggingBrush && dragStart !== null && dragCurr !== null) {
      const lo = Math.max(0, Math.min(dragStart, dragCurr))
      const hi = Math.min(mainTurns.length - 1, Math.max(dragStart, dragCurr))
      return [lo, hi]
    }
    if (!brush) return null
    const lo = Math.max(0, Math.min(brush[0], mainTurns.length - 1))
    const hi = Math.min(mainTurns.length - 1, Math.max(brush[1], lo))
    return [lo, hi]
  }, [brush, isDraggingBrush, dragStart, dragCurr, mainTurns.length])

  const slicedMainTurns = useMemo(() => {
    if (mainTurns.length === 0) return []
    if (!liveBrush) return mainTurns
    return mainTurns.slice(liveBrush[0], liveBrush[1] + 1)
  }, [mainTurns, liveBrush])

  const slicedSidecars = useMemo(() => {
    if (slicedMainTurns.length === 0) return sidecarTurns
    if (!liveBrush) return sidecarTurns
    const minTs = slicedMainTurns[0].node.ts_ms - 2_000
    const last = slicedMainTurns[slicedMainTurns.length - 1].node
    const maxTs = last.ts_ms + Math.max(0, last.duration_ms) + 5_000
    return sidecarTurns.filter((s) => s.node.ts_ms >= minTs && s.node.ts_ms <= maxTs)
  }, [slicedMainTurns, sidecarTurns, liveBrush])

  const slicedBranches = useMemo(() => {
    if (slicedMainTurns.length === 0) return branchTurns
    if (!liveBrush) return branchTurns
    const inMain = new Set(slicedMainTurns.map((x) => x.node.id))
    const minTs = slicedMainTurns[0].node.ts_ms - 2_000
    const last = slicedMainTurns[slicedMainTurns.length - 1].node
    const maxTs = last.ts_ms + Math.max(0, last.duration_ms) + 5_000
    return branchTurns.filter(
      (b) =>
        (b.forkFromCallId !== null && b.forkFromCallId !== undefined && inMain.has(b.forkFromCallId)) ||
        (b.node.ts_ms >= minTs && b.node.ts_ms <= maxTs),
    )
  }, [slicedMainTurns, branchTurns, liveBrush])

  const effectiveExtraAuxTurns = useMemo(() => {
    const aux: EnrichedTurn[] = [...slicedBranches, ...slicedSidecars]
    if (
      rollupTreeMetrics &&
      activeRootSession &&
      activeRootSession.childSessions.length > 0 &&
      activeChildId === null &&
      !liveBrush
    ) {
      for (const ch of activeRootSession.childSessions) {
        aux.push(...ch.mainTurns, ...ch.branchTurns, ...ch.sidecarTurns)
      }
    }
    return aux
  }, [slicedBranches, slicedSidecars, rollupTreeMetrics, activeRootSession, activeChildId, liveBrush])

  const sliceLabel = useMemo(() => {
    if (slicedMainTurns.length === 0) return '—'
    const first = slicedMainTurns[0]
    const last = slicedMainTurns[slicedMainTurns.length - 1]
    const turnSpan = liveBrush
      ? `T${liveBrush[0] + 1}..T${liveBrush[1] + 1}`
      : `T1..T${mainTurns.length}`
    return `${turnSpan} (#${first.node.id}..#${last.node.id})`
  }, [slicedMainTurns, liveBrush, mainTurns.length])

  const sliceMetrics = useMemo(
    () =>
      computeSliceMetrics(
        sliceLabel,
        slicedMainTurns,
        effectiveExtraAuxTurns,
        includeSidecars || (rollupTreeMetrics && activeChildId === null && !liveBrush),
      ),
    [sliceLabel, slicedMainTurns, effectiveExtraAuxTurns, includeSidecars, rollupTreeMetrics, activeChildId, liveBrush],
  )

  const sliceCompacts = useMemo(() => {
    if (slicedMainTurns.length === 0) return []
    const idSet = new Set(slicedMainTurns.map((x) => x.node.id))
    return activeCompacts.filter((c) => idSet.has(c.afterCallId) || idSet.has(c.beforeCallId))
  }, [activeCompacts, slicedMainTurns])

  const sliceCallIds = useMemo(() => {
    const useAux = includeSidecars || (rollupTreeMetrics && activeChildId === null && !liveBrush)
    const list = useAux ? [...slicedMainTurns, ...effectiveExtraAuxTurns] : slicedMainTurns
    return list.map((t) => t.node.id)
  }, [slicedMainTurns, effectiveExtraAuxTurns, includeSidecars, rollupTreeMetrics, activeChildId, liveBrush])

  // 轮次时间线筛选集合
  const zeroOrCliffTurns = useMemo(
    () => slicedMainTurns.filter((x) => x.isZeroOrCliff),
    [slicedMainTurns],
  )
  const userQuestionTurns = useMemo(
    () =>
      slicedMainTurns.filter(
        (x) => x.turnIndex === 1 || x.node.has_user_turn || Boolean(x.node.user_preview),
      ),
    [slicedMainTurns],
  )
  const compactBoundaryTurns = useMemo(() => {
    const ids = new Set<number>()
    for (const c of sliceCompacts) {
      ids.add(c.beforeCallId)
      ids.add(c.afterCallId)
    }
    return slicedMainTurns.filter((x) => ids.has(x.node.id) || x.isCompactAfter)
  }, [slicedMainTurns, sliceCompacts])

  const filteredTimelineTurns = useMemo(() => {
    if (turnTab === 'zero') return zeroOrCliffTurns
    if (turnTab === 'questions') return userQuestionTurns
    if (turnTab === 'branches') return slicedBranches
    if (turnTab === 'sidecars') return slicedSidecars
    if (turnTab === 'compacts') return compactBoundaryTurns
    return slicedMainTurns
  }, [turnTab, slicedMainTurns, zeroOrCliffTurns, userQuestionTurns, slicedBranches, slicedSidecars, compactBoundaryTurns])

  useEffect(() => {
    setTurnPage(1)
  }, [turnTab, liveBrush, activeSessionId, activeChildId])

  const TURN_PAGE_SIZE = 10
  const pagedTimelineTurns = useMemo(
    () =>
      filteredTimelineTurns.slice(
        (turnPage - 1) * TURN_PAGE_SIZE,
        turnPage * TURN_PAGE_SIZE,
      ),
    [filteredTimelineTurns, turnPage],
  )

  // L2：对当前刷选区间（防抖 220ms）请求 /api/analytics/slice-anatomy
  useEffect(() => {
    if (fallbackMode || sliceCallIds.length === 0 || isDraggingBrush) {
      if (sliceCallIds.length === 0) setAnatomy(null)
      return
    }
    const ctrl = new AbortController()
    const timer = setTimeout(() => {
      setAnatomyLoading(true)
      fetchSliceAnatomy(sliceCallIds, ctrl.signal)
        .then((res) => {
          if (!ctrl.signal.aborted) setAnatomy(res)
        })
        .catch(() => {
          if (!ctrl.signal.aborted) setAnatomy(null)
        })
        .finally(() => {
          if (!ctrl.signal.aborted) setAnatomyLoading(false)
        })
    }, 220)
    return () => {
      clearTimeout(timer)
      ctrl.abort()
    }
  }, [sliceCallIds, fallbackMode, isDraggingBrush])

  // 默认自动聚焦：优先选段内第一个非首轮缓存归零/骤降点 → 否则第一个提问轮 → 否则末尾轮
  useEffect(() => {
    if (slicedMainTurns.length === 0) {
      setInspectedCallId(null)
      setCacheDiff(null)
      return
    }
    const inSliceIds = new Set(slicedMainTurns.map((x) => x.node.id))
    if (inspectedCallId && inSliceIds.has(inspectedCallId)) return
    const midZero = slicedMainTurns.find((x, i) => i > 0 && x.isZeroOrCliff)
    const anyCliff = slicedMainTurns.find((x) => x.isCacheCliff)
    const target = midZero ?? anyCliff ?? slicedMainTurns[slicedMainTurns.length - 1]
    setInspectedCallId(target.node.id)
  }, [slicedMainTurns, inspectedCallId])

  const allInspectableTurns = useMemo(
    () => [...mainTurns, ...branchTurns, ...sidecarTurns],
    [mainTurns, branchTurns, sidecarTurns],
  )

  // 加载当前检视单轮（及并排对比的左轮）的问答正文 + 缓存首变块诊断
  const comparePair: [EnrichedTurn, EnrichedTurn] | null = useMemo(() => {
    if (!compareActive) return null
    if (compareIds.length === 2) {
      const [idA, idB] = [...compareIds].sort((a, b) => a - b)
      const tA = allInspectableTurns.find((x) => x.node.id === idA)
      const tB = allInspectableTurns.find((x) => x.node.id === idB)
      if (tA && tB) return [tA, tB]
    }
    if (inspectedCallId) {
      const bTurn = branchTurns.find((x) => x.node.id === inspectedCallId)
      if (bTurn?.forkFromCallId) {
        const pTurn = mainTurns.find((x) => x.node.id === bTurn.forkFromCallId)
        if (pTurn) return [pTurn, bTurn]
      }
      const scTurn = sidecarTurns.find((x) => x.node.id === inspectedCallId)
      if (scTurn?.node.causal_parent_id) {
        const pTurn = mainTurns.find((x) => x.node.id === scTurn.node.causal_parent_id)
        if (pTurn) return [pTurn, scTurn]
      }
      const idx = mainTurns.findIndex((x) => x.node.id === inspectedCallId)
      if (idx > 0) return [mainTurns[idx - 1], mainTurns[idx]]
    }
    return null
  }, [compareActive, compareIds, inspectedCallId, allInspectableTurns, branchTurns, sidecarTurns, mainTurns])

  const rightTargetId = comparePair ? comparePair[1].node.id : inspectedCallId
  const leftTargetId = comparePair ? comparePair[0].node.id : null

  useEffect(() => {
    if (!rightTargetId) {
      setInspectedContent(null)
      setCompareLeftContent(null)
      setCompareRightSeq(null)
      setCompareLeftSeq(null)
      setCacheDiff(null)
      return
    }
    let cancelled = false
    setContentLoading(true)
    setDiffLoading(!fallbackMode)
    Promise.all([
      loadCallContentCached(rightTargetId),
      leftTargetId ? loadCallContentCached(leftTargetId) : Promise.resolve(null),
      leftTargetId && !fallbackMode ? loadCallSequenceCached(rightTargetId) : Promise.resolve(null),
      leftTargetId && !fallbackMode ? loadCallSequenceCached(leftTargetId) : Promise.resolve(null),
      !fallbackMode ? fetchCacheDiff(rightTargetId, leftTargetId).catch(() => null) : Promise.resolve(null),
    ])
      .then(([rc, lc, rSeq, lSeq, diff]) => {
        if (cancelled) return
        setInspectedContent(rc)
        setCompareLeftContent(lc)
        setCompareRightSeq(rSeq)
        setCompareLeftSeq(lSeq)
        setCacheDiff(diff)
      })
      .finally(() => {
        if (!cancelled) {
          setContentLoading(false)
          setDiffLoading(false)
        }
      })
    return () => {
      cancelled = true
    }
  }, [rightTargetId, leftTargetId, fallbackMode, loadCallContentCached, loadCallSequenceCached])

  const processOptions = useMemo(() => {
    const map = new Map<string, number>()
    for (const p of facets?.processes ?? []) map.set(p.process_name, p.calls)
    for (const n of nodes) {
      const k = n.process_name ?? ''
      if (!map.has(k)) map.set(k, 1)
    }
    return [...map.entries()]
      .filter(([k]) => k !== '')
      .sort((a, b) => b[1] - a[1])
      .map(([raw, cnt]) => ({
        value: raw,
        label: `${processLabel(raw)} (${cnt})`,
      }))
  }, [facets, nodes])

  const modelOptions = useMemo(() => {
    const map = new Map<string, number>()
    for (const n of nodes) {
      const m = n.model || '未记录模型'
      map.set(m, (map.get(m) ?? 0) + 1)
    }
    for (const m of selectedModels) if (!map.has(m)) map.set(m, 0)
    return [...map.entries()]
      .sort((a, b) => b[1] - a[1])
      .map(([m, cnt]) => ({
        value: m,
        label: cnt > 0 ? `${modelLabel(m)} (${cnt})` : modelLabel(m),
      }))
  }, [nodes, selectedModels])

  const applyIdSlice = () => {
    const lo = fromIdInput ?? undefined
    const hi = toIdInput ?? undefined
    if (lo !== undefined && hi !== undefined && lo > hi) {
      setFromIdInput(hi)
      setToIdInput(lo)
      setAppliedIdBounds({ fromId: hi, toId: lo })
    } else {
      setAppliedIdBounds({ fromId: lo, toId: hi })
    }
    setActiveSessionId('__all__')
  }

  const handleCopyReport = async () => {
    const md = generateSliceMarkdownReport({
      metrics: sliceMetrics,
      processName: activeSession?.processName ?? (selectedProcesses[0] || null),
      pid: activeSession?.pid ?? null,
      compacts: sliceCompacts,
      anatomy,
      locale,
    })
    try {
      await navigator.clipboard.writeText(md)
      void message.success(t('analytics.reportCopied'))
    } catch {
      const ta = document.createElement('textarea')
      ta.value = md
      document.body.appendChild(ta)
      ta.select()
      document.execCommand('copy')
      document.body.removeChild(ta)
      void message.success(t('analytics.reportCopied'))
    }
  }

  const openHeavyBlobPreview = async (blob: HeavyBlob) => {
    setPreviewBlob({ blob, text: formatBlockTextForDiff(blob.preview), loading: true })
    try {
      const full = await loadBlobCached(blob.content_id)
      setPreviewBlob({
        blob,
        text: full !== null ? formatBlockTextForDiff(full) : formatBlockTextForDiff(blob.preview || t('common.loadFailed')),
        loading: false,
      })
    } catch {
      setPreviewBlob({ blob, text: formatBlockTextForDiff(blob.preview || t('common.loadFailed')), loading: false })
    }
  }

  const inspectedIdx = useMemo(
    () => mainTurns.findIndex((x) => x.node.id === inspectedCallId),
    [mainTurns, inspectedCallId],
  )
  const inspectedTurn = useMemo(
    () =>
      inspectedIdx >= 0
        ? mainTurns[inspectedIdx]
        : branchTurns.find((x) => x.node.id === inspectedCallId) ??
          sidecarTurns.find((x) => x.node.id === inspectedCallId) ??
          null,
    [inspectedIdx, mainTurns, branchTurns, sidecarTurns, inspectedCallId],
  )
  const prevTurnInMain = useMemo(() => {
    if (inspectedIdx > 0) return mainTurns[inspectedIdx - 1]
    if (inspectedTurn?.role === 'branch' && inspectedTurn.forkFromCallId) {
      return mainTurns.find((x) => x.node.id === inspectedTurn.forkFromCallId) ?? null
    }
    if (inspectedTurn?.role === 'sidecar' && inspectedTurn.node.causal_parent_id) {
      return mainTurns.find((x) => x.node.id === inspectedTurn.node.causal_parent_id) ?? null
    }
    return null
  }, [inspectedIdx, mainTurns, inspectedTurn])
  const nextTurnInMain =
    inspectedIdx >= 0 && inspectedIdx + 1 < mainTurns.length ? mainTurns[inspectedIdx + 1] : null

  const focusTurn = (callId: number, scrollToInspector = false) => {
    setCompareActive(false)
    setInspectedCallId(callId)
    if (scrollToInspector) {
      setTimeout(() => {
        inspectorRef.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' })
      }, 40)
    }
  }

  const toggleCompareCheck = (callId: number) => {
    setCompareIds((prev) => {
      if (prev.includes(callId)) {
        const next = prev.filter((x) => x !== callId)
        if (next.length < 2) setCompareActive(false)
        return next
      }
      const next = prev.length >= 2 ? [prev[1], callId] : [...prev, callId]
      if (next.length === 2) setCompareActive(true)
      return next
    })
  }

  const zeroReasonLabel = (r: ZeroCacheReason | null): { text: string; color: string } | null => {
    if (!r) return null
    switch (r) {
      case 'cold_start':
        return { text: t('analytics.reasonColdStart'), color: 'default' }
      case 'compact_rebuild':
        return { text: t('analytics.reasonCompactRebuild'), color: 'purple' }
      case 'ttl_expired':
        return { text: t('analytics.reasonTtlExpired'), color: 'orange' }
      case 'model_switched':
        return { text: t('analytics.reasonModelSwitched'), color: 'gold' }
      case 'prefix_or_miss':
        return { text: t('analytics.reasonPrefixOrMiss'), color: 'red' }
    }
  }

  // SVG 水位双轴图刷选事件（带 6px 拖拽阈值防误触，单击稳准选柱，双击直接开抽屉）
  const svgRef = useRef<SVGSVGElement | null>(null)
  const CHART_W = 1040
  const CHART_H = 250
  const PAD_L = 56
  const PAD_R = 52
  const PAD_T = 24
  const PAD_B = 34
  const PLOT_W = CHART_W - PAD_L - PAD_R
  const PLOT_H = CHART_H - PAD_T - PAD_B

  const indexFromClientX = (clientX: number): number | null => {
    if (!svgRef.current || mainTurns.length === 0) return null
    const rect = svgRef.current.getBoundingClientRect()
    if (rect.width <= 0) return null
    const svgX = ((clientX - rect.left) / rect.width) * CHART_W
    const rel = (svgX - PAD_L) / PLOT_W
    const idx = Math.floor(rel * mainTurns.length)
    return Math.max(0, Math.min(mainTurns.length - 1, idx))
  }

  const maxWater = useMemo(() => {
    let m = 1000
    for (const t of mainTurns) if (t.totalInput > m) m = t.totalInput
    return m
  }, [mainTurns])

  const pctStr = (v: number | null) => (v === null ? '—' : `${(v * 100).toFixed(1)}%`)
  const apiSharePct =
    sliceMetrics.wallClockMs > 0
      ? Math.min(100, (sliceMetrics.activeApiSpanMs / sliceMetrics.wallClockMs) * 100)
      : 0
  const toolSharePct =
    sliceMetrics.wallClockMs > 0
      ? Math.min(100 - apiSharePct, (sliceMetrics.toolExecMs / sliceMetrics.wallClockMs) * 100)
      : 0
  const idleSharePct = Math.max(0, 100 - apiSharePct - toolSharePct)

  const renderDigestBox = (turn: EnrichedTurn, content: CallContent | null) => {
    const digest = parseTurnDigest(content)
    const directPrompt =
      digest.prompts.length > 0 ? digest.prompts.join('\n\n') : (turn.node.user_preview ?? '')
    return (
      <div className="analytics-turn-digest">
        {directPrompt ? (
          <div className="atd-block prompt">
            <div className="atd-label">
              <MessageOutlined /> {t('analytics.turnUserAsked')} (Q{turn.questionIndex})
            </div>
            <pre className="atd-text">{directPrompt}</pre>
          </div>
        ) : turn.questionPreview ? (
          <div className="atd-block context-q">
            <div className="atd-label">
              <MessageOutlined /> {t('analytics.turnContextAsked', { idx: turn.questionIndex })}
            </div>
            <pre className="atd-text">{turn.questionPreview}</pre>
          </div>
        ) : null}

        {digest.thinking && (
          <details className="atd-details">
            <summary>{t('analytics.turnThinking', { chars: digest.thinking.length })}</summary>
            <pre className="atd-text think">{digest.thinking}</pre>
          </details>
        )}

        {(digest.replies.length > 0 || digest.tools.length > 0) ? (
          <div className="atd-block reply">
            <div className="atd-label">
              <ToolOutlined /> {t('analytics.turnModelReply')}
            </div>
            {digest.replies.length > 0 && (
              <pre className="atd-text">{digest.replies.join('\n\n')}</pre>
            )}
            {digest.tools.length > 0 && (
              <div className="atd-tools mono">
                {digest.tools.slice(0, 8).map((tl, idx) => (
                  <div key={idx} className="atd-tool-line">{tl}</div>
                ))}
                {digest.tools.length > 8 && (
                  <div className="secondary">+{digest.tools.length - 8} more…</div>
                )}
              </div>
            )}
          </div>
        ) : !directPrompt ? (
          <div className="panel-hint">{t('analytics.turnNoContent')}</div>
        ) : null}
      </div>
    )
  }

  const activeTopicTitle = useMemo(() => {
    if (!activeRootSession) return t('analytics.scopeAllLoaded')
    const custom = activeAnnotatedItem?.customLabel ?? ''
    const autoPrompt =
      titleMode === 'last'
        ? (activeRootSession.lastPrompt ?? activeRootSession.firstPrompt)
        : (activeRootSession.firstPrompt ?? activeRootSession.lastPrompt)
    return (
      custom ||
      autoPrompt ||
      `${modelLabel(activeRootSession.primaryModel)} · ${t('analytics.noPromptFallback')}`
    )
  }, [activeRootSession, activeAnnotatedItem, titleMode, t])

  return (
    <div className="page-stack analytics-page">
      {/* 1. 顶部统一筛选框（日/周/月/年/日期 或 #ID 区间 / 进程 / 模型 / 搜索 / 排序 / 特征快筛全部合一） */}
      <section ref={filterTopRef} className="analytics-unified-filter">
        <div className="auf-row1">
          <Segmented
            size="small"
            value={scopeMode === 'id' ? 'id' : gran}
            onChange={(v) => {
              if (v === 'id') {
                setScopeMode('id')
                if (fromIdInput === null && facets && facets.max_id > 0) {
                  const defFrom = Math.max(facets.min_id, facets.max_id - 200)
                  setFromIdInput(defFrom)
                  setAppliedIdBounds({ fromId: defFrom, toId: undefined })
                }
              } else {
                setScopeMode('range')
                onGranChange(v as Gran)
              }
            }}
            options={[
              { label: t('range.day'), value: 'day' },
              { label: t('range.week'), value: 'week' },
              { label: t('range.month'), value: 'month' },
              { label: t('range.year'), value: 'year' },
              { label: t('analytics.modeIdShort'), value: 'id' },
            ]}
          />
          {scopeMode === 'range' ? (
            <div className="analytics-id-inputs">
              <Tooltip
                title={t('range.rangeNote', {
                  from: fmtRangeDay(range[0]),
                  to: fmtRangeDay(range[1]),
                  gran: granLabelCN(gran),
                })}
              >
                <DatePicker
                  size="small"
                  allowClear={false}
                  style={{ width: 114 }}
                  value={dayjs(
                    `${anchor.y}-${String(anchor.m).padStart(2, '0')}-${String(anchor.d).padStart(2, '0')}`,
                  )}
                  onChange={(d) => {
                    if (d) onGotoDay(d.year(), d.month() + 1, d.date())
                  }}
                  disabledDate={(cur) => cur.isAfter(dayjs(), 'day')}
                />
              </Tooltip>
              {!isTodayAnchor && (
                <Button
                  size="small"
                  onClick={() => onGotoDay(today.y, today.m, today.d)}
                >
                  {t('range.today')}
                </Button>
              )}
            </div>
          ) : (
            <div className="analytics-id-inputs">
              <InputNumber
                size="small"
                min={1}
                placeholder={t('analytics.fromIdPlaceholder')}
                prefix="#"
                value={fromIdInput}
                onChange={(v) => setFromIdInput(v)}
                onPressEnter={applyIdSlice}
                style={{ width: 108 }}
              />
              <span className="secondary">..</span>
              <InputNumber
                size="small"
                min={1}
                placeholder={t('analytics.toIdPlaceholder')}
                prefix="#"
                value={toIdInput}
                onChange={(v) => setToIdInput(v)}
                onPressEnter={applyIdSlice}
                style={{ width: 132 }}
              />
              <Button type="primary" size="small" onClick={applyIdSlice}>
                {t('analytics.applySlice')}
              </Button>
            </div>
          )}
          <Select
            size="small"
            mode="multiple"
            allowClear
            maxTagCount="responsive"
            placeholder={t('analytics.processPlaceholder')}
            value={selectedProcesses}
            onChange={setSelectedProcesses}
            options={processOptions}
            style={{ minWidth: 118, maxWidth: 190 }}
          />
          <Select
            size="small"
            mode="multiple"
            allowClear
            maxTagCount="responsive"
            placeholder={t('analytics.modelPlaceholder')}
            value={selectedModels}
            onChange={setSelectedModels}
            options={modelOptions}
            style={{ minWidth: 118, maxWidth: 190 }}
          />
          <Input
            size="small"
            className="auf-search"
            allowClear
            prefix={<SearchOutlined style={{ color: '#64748b' }} />}
            placeholder={t('analytics.sessionSearchPlaceholder')}
            value={sessionSearch}
            onChange={(e) => setSessionSearch(e.target.value)}
          />

          <div className="analytics-toolbar-actions">
            <Tooltip title={t('analytics.includeSidecarsTip')}>
              <label className="analytics-switch-label" style={{ fontSize: 12.5 }}>
                <Switch size="small" checked={includeSidecars} onChange={setIncludeSidecars} />
                <span>{t('analytics.includeSidecarsShort')}</span>
              </label>
            </Tooltip>
            <Tooltip title={pinnedSliceA ? t('analytics.clearPinA') : t('analytics.pinAsA')}>
              <Button
                size="small"
                icon={pinnedSliceA ? <PushpinFilled /> : <PushpinOutlined />}
                type={pinnedSliceA ? 'primary' : 'default'}
                ghost={Boolean(pinnedSliceA)}
                onClick={() => setPinnedSliceA(pinnedSliceA ? null : sliceMetrics)}
                disabled={sliceMetrics.totalCalls === 0}
              >
                {pinnedSliceA ? t('analytics.clearPinAShort') : t('analytics.pinAsAShort')}
              </Button>
            </Tooltip>
            <Tooltip title={t('analytics.copyReport')}>
              <Button
                size="small"
                icon={<CopyOutlined />}
                onClick={() => void handleCopyReport()}
                disabled={sliceMetrics.totalCalls === 0}
              >
                {t('analytics.copyReportShort')}
              </Button>
            </Tooltip>
            <Button
              size="small"
              icon={<ReloadOutlined />}
              loading={loading}
              onClick={() => void loadData()}
            />
          </div>
        </div>

        <div className="auf-row2">
          <div className="auf-count">
            <NodeIndexOutlined style={{ color: '#2563eb' }} />
            <strong>{t('analytics.sessionsHeading', { count: visibleSessions.length })}</strong>
            {foldedSingleCount > 0 && (
              <Tooltip title={t('analytics.hideSingleTurnNote', { count: foldedSingleCount })}>
                <span className="count-badge">+{foldedSingleCount}</span>
              </Tooltip>
            )}
            {scopeMode === 'range' && (
              <span className="mono secondary" style={{ fontSize: 11.5 }}>
                {gran === 'day'
                  ? fmtRangeDay(range[0]).slice(5)
                  : `${fmtRangeDay(range[0]).slice(5)}~${fmtRangeDay(range[1] - 1).slice(5)}`}
              </span>
            )}
          </div>

          <Segmented
            size="small"
            value={sessionSort}
            onChange={(v) => setSessionSort(v as typeof sessionSort)}
            options={[
              { label: t('analytics.sortRecent'), value: 'recent' },
              { label: t('analytics.sortTokens'), value: 'tokens' },
              { label: t('analytics.sortTurns'), value: 'turns' },
            ]}
          />

          <div className="asr-chips">
            <button
              type="button"
              className={`asr-chip ${sessionQuickFilter === 'all' ? 'active' : ''}`}
              onClick={() => setSessionQuickFilter('all')}
            >
              {t('analytics.qfAll')}
            </button>
            <button
              type="button"
              className={`asr-chip ${sessionQuickFilter === 'long' ? 'active' : ''}`}
              onClick={() =>
                setSessionQuickFilter(sessionQuickFilter === 'long' ? 'all' : 'long')
              }
            >
              {t('analytics.qfLong')} ({quickFilterCounts.longCnt})
            </button>
            <button
              type="button"
              className={`asr-chip ${sessionQuickFilter === 'subagent' ? 'active' : ''}`}
              onClick={() =>
                setSessionQuickFilter(sessionQuickFilter === 'subagent' ? 'all' : 'subagent')
              }
            >
              {t('analytics.qfSubagent')} ({quickFilterCounts.subCnt})
            </button>
            <button
              type="button"
              className={`asr-chip ${sessionQuickFilter === 'compact' ? 'active' : ''}`}
              onClick={() =>
                setSessionQuickFilter(sessionQuickFilter === 'compact' ? 'all' : 'compact')
              }
            >
              {t('analytics.qfCompact')} ({quickFilterCounts.cmpCnt})
            </button>
            {pinnedTotalCount > 0 && (
              <button
                type="button"
                className={`asr-chip ${sessionQuickFilter === 'pinned' ? 'active' : ''}`}
                onClick={() =>
                  setSessionQuickFilter(sessionQuickFilter === 'pinned' ? 'all' : 'pinned')
                }
              >
                {t('analytics.qfPinned')} ({pinnedTotalCount})
              </button>
            )}
          </div>

          <div className="auf-opts">
            <Tooltip title={titleMode === 'last' ? t('analytics.titleByLast') : t('analytics.titleByFirst')}>
              <span>
                <Segmented
                  size="small"
                  value={titleMode}
                  onChange={(v) =>
                    saveAnnStore({
                      ...annStore,
                      title_mode: v as 'last' | 'first',
                    })
                  }
                  options={[
                    { label: t('analytics.titleShortLast'), value: 'last' },
                    { label: t('analytics.titleShortFirst'), value: 'first' },
                  ]}
                />
              </span>
            </Tooltip>
            {hasMultiTurnSession && (
              <label className="analytics-switch-label" style={{ fontSize: 12.5 }}>
                <Switch
                  size="small"
                  checked={hideSingleTurn}
                  onChange={(chk) => saveAnnStore({ ...annStore, hide_single_turn: chk })}
                />
                <span>{t('analytics.hideSingleTurn')}</span>
              </label>
            )}
          </div>
        </div>
      </section>

      {fallbackMode && <Alert type="info" showIcon title={t('analytics.fallbackAlert')} />}
      {error && <Alert type="warning" showIcon title={error} />}

      {loading && nodes.length === 0 ? (
        <div className="dash-empty center"><Spin /></div>
      ) : nodes.length === 0 ? (
        <div className="dash-empty"><Empty description={t('analytics.emptyAnalytics')} /></div>
      ) : (
        <>
          {/* 2. 全宽紧凑常驻会话列表（约 5~6 行高度可滚，按天吸顶分组，选中行列表内同步锚定） */}
          <section className="analytics-session-list-panel">
            <div ref={sessionListScrollRef} className="asl-scroll">
              <div
                role="button"
                tabIndex={0}
                className={`asl-row all-scope ${activeSessionId === '__all__' ? 'active' : ''}`}
                onClick={() => setActiveSessionId('__all__')}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault()
                    setActiveSessionId('__all__')
                  }
                }}
              >
                <div className="asl-lead">
                  <strong>{t('analytics.scopeAllLoaded')}</strong>
                </div>
                <div className="asl-topic-wrap">
                  <span className="asl-topic secondary">
                    {t('analytics.scopeAllMeta', { calls: nodes.length, sessions: sessions.length })}
                  </span>
                </div>
                <div className="asl-tail mono">
                  <span className="asl-time">
                    #{Math.min(...nodes.map((n) => n.id))}..#{Math.max(...nodes.map((n) => n.id))}
                  </span>
                </div>
              </div>

              {groupedVisibleSessions.length === 0 ? (
                <div className="asl-empty">{t('analytics.emptyFilteredSessions')}</div>
              ) : (
                groupedVisibleSessions.map((grp) => (
                  <Fragment key={grp.key}>
                    <div className="asl-group-head">
                      <span>{grp.title}</span>
                      <span className="mono">{grp.items.length}</span>
                    </div>
                    {grp.items.map((item, rankIdx) => {
                      const { session: s, pinned, customLabel, tags } = item
                      const autoPrompt =
                        titleMode === 'last'
                          ? (s.lastPrompt ?? s.firstPrompt)
                          : (s.firstPrompt ?? s.lastPrompt)
                      const topicTitle =
                        customLabel || autoPrompt || `${modelLabel(s.primaryModel)} · ${t('analytics.noPromptFallback')}`
                      const tipLines: string[] = [
                        `${processLabel(s.processName)}${s.pid ? ` · PID ${s.pid}` : ''} · #${s.minCallId}..#${s.maxCallId}`,
                      ]
                      if (customLabel) tipLines.push(`🏷️ ${customLabel}`)
                      if (s.firstPrompt) tipLines.push(t('analytics.firstPromptTip', { text: s.firstPrompt }))
                      if (s.lastPrompt && s.lastPrompt !== s.firstPrompt) {
                        tipLines.push(t('analytics.lastPromptTip', { text: s.lastPrompt }))
                      }
                      const activeTime = sessionTimeLabel(s.endTsMs, locale === 'zh-CN')
                      const isSelected = activeRootSession?.id === s.id && activeSessionId !== '__all__'
                      const treeTokens = s.treeTotalInputTokens + s.treeTotalOutputTokens

                      return (
                        <div
                          role="button"
                          tabIndex={0}
                          key={s.id}
                          className={`asl-row ${pinned ? 'pinned' : ''} ${isSelected ? 'active' : ''}`}
                          onClick={() => setActiveSessionId(s.id)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' || e.key === ' ') {
                              e.preventDefault()
                              setActiveSessionId(s.id)
                            }
                          }}
                        >
                          <div className="asl-lead">
                            {grp.ranked ? (
                              <span className={`asr-rank mono ${rankIdx < 3 ? 'top' : ''}`}>
                                #{rankIdx + 1}
                              </span>
                            ) : pinned ? (
                              <PushpinFilled style={{ color: '#d97706', fontSize: 11.5, flexShrink: 0 }} />
                            ) : null}
                            <strong>{processLabel(s.processName)}</strong>
                            <span className="asl-model">{modelLabel(s.primaryModel)}</span>
                          </div>

                          <div className="asl-topic-wrap">
                            <Tooltip
                              title={<div style={{ whiteSpace: 'pre-wrap' }}>{tipLines.join('\n\n')}</div>}
                              placement="topLeft"
                            >
                              <span className={`asl-topic ${customLabel ? 'custom' : ''}`}>
                                {customLabel ? <TagOutlined style={{ color: '#2563eb', marginRight: 4 }} /> : null}
                                {topicTitle}
                              </span>
                            </Tooltip>
                            {tags.length > 0 && (
                              <span className="asl-tags">
                                {tags.map((tg) => (
                                  <Tag
                                    key={tg}
                                    color="geekblue"
                                    style={{ marginInlineEnd: 0, fontSize: 10.5, lineHeight: '16px', paddingInline: 5 }}
                                  >
                                    {tg}
                                  </Tag>
                                ))}
                              </span>
                            )}
                          </div>

                          <div className="asl-badges mono">
                            {s.childSessions.length > 0 && (
                              <span
                                className="asr-badge sub"
                                onClick={(e) => {
                                  e.stopPropagation()
                                  setActiveSessionId(s.id)
                                  if (s.childSessions[0]) {
                                    setTimeout(() => setActiveChildId(s.childSessions[0].id), 30)
                                  }
                                }}
                              >
                                ↳{s.childSessions.length}
                              </span>
                            )}
                            {s.sidecarTurns.length > 0 && (
                              <span
                                className="asr-badge sc"
                                onClick={(e) => {
                                  e.stopPropagation()
                                  jumpToSessionTab(s.id, 'sidecars')
                                }}
                              >
                                +{s.sidecarTurns.length}旁路
                              </span>
                            )}
                            {s.branchTurns.length > 0 && (
                              <span
                                className="asr-badge fork"
                                onClick={(e) => {
                                  e.stopPropagation()
                                  jumpToSessionTab(s.id, 'branches')
                                }}
                              >
                                ⑂{s.branchTurns.length}
                              </span>
                            )}
                            {s.compacts.length > 0 && (
                              <span
                                className="asr-badge cmp"
                                onClick={(e) => {
                                  e.stopPropagation()
                                  jumpToSessionTab(s.id, 'compacts')
                                }}
                              >
                                压×{s.compacts.length}
                              </span>
                            )}
                            {s.cacheCliffs.length > 0 && (
                              <span
                                className="asr-badge clf"
                                onClick={(e) => {
                                  e.stopPropagation()
                                  jumpToSessionTab(s.id, 'zero')
                                }}
                              >
                                骤×{s.cacheCliffs.length}
                              </span>
                            )}
                          </div>

                          <div className="asl-metrics mono">
                            <span className="asl-m-turns">{t('analytics.turnsUnit', { count: s.mainTurns.length })}</span>
                            <span className={`asl-m-tok ${sessionSort === 'tokens' ? 'asr-tok-strong' : ''}`}>
                              ∑{fmtTokens(treeTokens)}
                            </span>
                            <span className="asl-m-hit">{pctStr(s.weightedHitRate)}</span>
                          </div>

                          <div className="asl-tail">
                            <span className="asl-time mono">{activeTime}</span>
                            <Tooltip title={t('analytics.editSessionTip')}>
                              <button
                                type="button"
                                className="asc-icon-btn"
                                onClick={(e) => {
                                  e.stopPropagation()
                                  openEditSessionModal(item)
                                }}
                              >
                                <EditOutlined />
                              </button>
                            </Tooltip>
                            <Tooltip title={pinned ? t('analytics.unpinSessionTip') : t('analytics.pinSessionTip')}>
                              <button
                                type="button"
                                className={`asc-icon-btn ${pinned ? 'pinned' : ''}`}
                                onClick={(e) => {
                                  e.stopPropagation()
                                  togglePinSession(item)
                                }}
                              >
                                {pinned ? <PushpinFilled /> : <PushpinOutlined />}
                              </button>
                            </Tooltip>
                          </div>
                        </div>
                      )
                    })}
                  </Fragment>
                ))
              )}
            </div>
          </section>

          {/* 3. 选中会话的全局吸顶 Anchor 锚点条（向下滚动查看图表/时间线/Diff 时始终固定在视口顶部） */}
          <div className="analytics-active-anchor">
            <div className="aaa-main">
              <div className="aaa-left">
                <span className="aaa-pill">
                  <PushpinFilled /> {t('analytics.anchorCurrentLabel')}
                </span>
                {activeRootSession ? (
                  <>
                    <strong>{processLabel(activeRootSession.processName)}</strong>
                    <span className="aaa-model">
                      {modelLabel(activeSession?.primaryModel ?? activeRootSession.primaryModel)}
                    </span>
                    <span className="aaa-id mono">
                      #{activeRootSession.minCallId}..#{activeRootSession.maxCallId}
                    </span>
                    <span className="aaa-sep">·</span>
                    <span className="aaa-topic" title={activeTopicTitle}>
                      {activeAnnotatedItem?.customLabel ? (
                        <TagOutlined style={{ color: '#2563eb', marginRight: 4 }} />
                      ) : null}
                      {activeTopicTitle}
                    </span>
                    {(activeAnnotatedItem?.tags ?? []).map((tg) => (
                      <Tag
                        key={tg}
                        color="geekblue"
                        style={{ marginInlineEnd: 0, fontSize: 11, lineHeight: '16px', paddingInline: 5 }}
                      >
                        {tg}
                      </Tag>
                    ))}
                  </>
                ) : (
                  <>
                    <strong>{t('analytics.scopeAllLoaded')}</strong>
                    <span className="aaa-id mono">
                      {t('analytics.scopeAllMeta', { calls: nodes.length, sessions: sessions.length })}
                    </span>
                  </>
                )}
              </div>

              <div className="aaa-right">
                {liveBrush && (
                  <Tag
                    color="blue"
                    closable
                    onClose={() => setBrush(null)}
                    style={{ marginInlineEnd: 0 }}
                  >
                    {t('analytics.anchorSliceTag', { label: sliceLabel })}
                  </Tag>
                )}
                <div className="aaa-stats mono">
                  <span>{t('analytics.turnsUnit', { count: slicedMainTurns.length })}</span>
                  <span>∑{fmtTokens(sliceMetrics.totalInput + sliceMetrics.totalOutput)}</span>
                  <span className="aaa-hit">{pctStr(sliceMetrics.weightedHitRate)}</span>
                </div>
                {activeAnnotatedItem && (
                  <>
                    <Tooltip title={t('analytics.editSessionTip')}>
                      <button
                        type="button"
                        className="asc-icon-btn"
                        onClick={() => openEditSessionModal(activeAnnotatedItem)}
                      >
                        <EditOutlined />
                      </button>
                    </Tooltip>
                    <Tooltip
                      title={
                        activeAnnotatedItem.pinned
                          ? t('analytics.unpinSessionTip')
                          : t('analytics.pinSessionTip')
                      }
                    >
                      <button
                        type="button"
                        className={`asc-icon-btn ${activeAnnotatedItem.pinned ? 'pinned' : ''}`}
                        onClick={() => togglePinSession(activeAnnotatedItem)}
                      >
                        {activeAnnotatedItem.pinned ? <PushpinFilled /> : <PushpinOutlined />}
                      </button>
                    </Tooltip>
                  </>
                )}
                <Button
                  size="small"
                  icon={<ArrowUpOutlined />}
                  onClick={scrollToSessionList}
                >
                  {t('analytics.anchorBackToList')}
                </Button>
              </div>
            </div>

            {activeRootSession && activeRootSession.childSessions.length > 0 && (
              <div className="aaa-subbar">
                <div className="analytics-tree-pills">
                  <button
                    type="button"
                    className={`analytics-tree-pill ${activeChildId === null ? 'active' : ''}`}
                    onClick={() => setActiveChildId(null)}
                  >
                    <span className="atp-text">
                      {t('analytics.treeMainTab', { count: activeRootSession.mainTurns.length })}
                    </span>
                    <small className="mono">#{activeRootSession.minCallId}</small>
                  </button>
                  {activeRootSession.childSessions.map((ch, idx) => {
                    const crossProc =
                      ch.processName &&
                      ch.processName !== activeRootSession.processName
                        ? `${processLabel(ch.processName)} · `
                        : ''
                    const shortP = (ch.firstPrompt ?? ch.lastPrompt ?? '').slice(0, 22)
                    const tip = [
                      `${crossProc}${modelLabel(ch.primaryModel)} (#${ch.minCallId}..#${ch.maxCallId})`,
                      ch.parentCallId ? t('analytics.treeSpawnedFrom', { id: ch.parentCallId }) : '',
                      ch.firstPrompt ? `💬 ${ch.firstPrompt}` : '',
                    ]
                      .filter(Boolean)
                      .join('\n')
                    return (
                      <Tooltip key={ch.id} title={<div style={{ whiteSpace: 'pre-wrap' }}>{tip}</div>}>
                        <button
                          type="button"
                          className={`analytics-tree-pill ${activeChildId === ch.id ? 'active' : ''}`}
                          onClick={() => setActiveChildId(ch.id)}
                        >
                          <span className="atp-text">
                            {t('analytics.treeSubTab', {
                              idx: idx + 1,
                              model: `${crossProc}${modelLabel(ch.primaryModel)}`,
                              count: ch.mainTurns.length,
                            })}
                            {shortP ? ` · ${shortP}` : ''}
                          </span>
                        </button>
                      </Tooltip>
                    )
                  })}
                </div>
                {activeChildId === null && !liveBrush && (
                  <label className="analytics-switch-label" style={{ fontSize: 12 }}>
                    <Switch
                      size="small"
                      checked={rollupTreeMetrics}
                      onChange={setRollupTreeMetrics}
                    />
                    <span>
                      {t('analytics.treeRollupSwitch', {
                        count: activeRootSession.childSessions.length,
                        tokens: fmtTokens(activeRootSession.treeTotalInputTokens),
                      })}
                    </span>
                  </label>
                )}
              </div>
            )}
          </div>

          {/* 4. 全宽上下文水位爬坡 & 缓存命中双轴交互刷选图 */}
          <section className="dash-chart analytics-chart-panel">

            <div className="analytics-chart-header">
              <div>
                <div className="dash-chart-title" style={{ marginBottom: 4 }}>{t('analytics.chartTitle')}</div>
                <div className="panel-hint">
                  {t('analytics.chartBrushHint', { label: sliceLabel })}
                </div>
              </div>
              <div className="analytics-chart-actions">
                {liveBrush && (
                  <Button size="small" onClick={() => setBrush(null)}>
                    {t('analytics.resetBrush')}
                  </Button>
                )}
              </div>
            </div>

            <div className="dash-legend" style={{ marginBottom: 10 }}>
              <span className="dash-legend-item"><i className="dash-swatch" style={{ background: '#3b82f6' }} />{t('analytics.legendCached')}</span>
              <span className="dash-legend-item"><i className="dash-swatch" style={{ background: '#f59e0b' }} />{t('analytics.legendUncached')}</span>
              <span className="dash-legend-item"><i className="dash-swatch" style={{ background: '#10b981', borderRadius: '50%' }} />{t('analytics.legendHitRate')}</span>
              <span className="dash-legend-item"><i className="dash-swatch" style={{ background: '#7c3aed' }} />{t('analytics.legendCompact')}</span>
              <span className="dash-legend-item"><i className="dash-swatch" style={{ background: '#ef4444', borderRadius: '50%' }} />{t('analytics.legendCliff')}</span>
            </div>

            {mainTurns.length > 0 && (
              <div className="analytics-svg-wrap">
                <svg
                  ref={svgRef}
                  viewBox={`0 0 ${CHART_W} ${CHART_H}`}
                  className="analytics-svg"
                  onDoubleClick={(e) => {
                    const idx = indexFromClientX(e.clientX)
                    if (idx !== null && mainTurns[idx]) {
                      onOpenCall(mainTurns[idx].node.id)
                    }
                  }}
                  onMouseDown={(e) => {
                    const idx = indexFromClientX(e.clientX)
                    if (idx !== null) {
                      setDragStart(idx)
                      setDragStartX(e.clientX)
                      setDragCurr(idx)
                      setIsDraggingBrush(false)
                    }
                  }}
                  onMouseMove={(e) => {
                    const idx = indexFromClientX(e.clientX)
                    setHoverIdx(idx)
                    if (dragStart !== null && idx !== null) {
                      setDragCurr(idx)
                      if (Math.abs(e.clientX - dragStartX) >= 6 && idx !== dragStart) {
                        setIsDraggingBrush(true)
                      }
                    }
                  }}
                  onMouseUp={() => {
                    if (dragStart !== null && dragCurr !== null) {
                      if (!isDraggingBrush) {
                        const clicked = mainTurns[dragStart]
                        if (clicked) focusTurn(clicked.node.id)
                      } else {
                        const lo = Math.min(dragStart, dragCurr)
                        const hi = Math.max(dragStart, dragCurr)
                        setBrush([lo, hi])
                      }
                    }
                    setDragStart(null)
                    setDragCurr(null)
                    setIsDraggingBrush(false)
                  }}
                  onMouseLeave={() => {
                    setHoverIdx(null)
                    if (isDraggingBrush && dragStart !== null && dragCurr !== null) {
                      setBrush([Math.min(dragStart, dragCurr), Math.max(dragStart, dragCurr)])
                    }
                    setDragStart(null)
                    setDragCurr(null)
                    setIsDraggingBrush(false)
                  }}
                >
                  {[0, 0.25, 0.5, 0.75, 1].map((ratio) => {
                    const y = PAD_T + PLOT_H * (1 - ratio)
                    return (
                      <g key={ratio}>
                        <line x1={PAD_L} y1={y} x2={CHART_W - PAD_R} y2={y} stroke="#edf1f7" strokeWidth={1} />
                        <text x={PAD_L - 8} y={y + 4} textAnchor="end" fontSize={11} fill="#7b8aa0" fontFamily="var(--font-mono)">
                          {fmtTokens(Math.round(maxWater * ratio))}
                        </text>
                        <text x={CHART_W - PAD_R + 8} y={y + 4} textAnchor="start" fontSize={11} fill="#10b981" fontFamily="var(--font-mono)">
                          {Math.round(ratio * 100)}%
                        </text>
                      </g>
                    )
                  })}

                  {liveBrush && (
                    <rect
                      x={PAD_L + (liveBrush[0] / mainTurns.length) * PLOT_W}
                      y={PAD_T - 4}
                      width={Math.max(4, ((liveBrush[1] - liveBrush[0] + 1) / mainTurns.length) * PLOT_W)}
                      height={PLOT_H + 8}
                      fill="rgba(37, 99, 235, 0.08)"
                      stroke="#3b82f6"
                      strokeDasharray="3 2"
                      rx={4}
                    />
                  )}

                  {mainTurns.map((turn, i) => {
                    const step = PLOT_W / mainTurns.length
                    const barW = Math.max(2, Math.min(26, step * 0.74))
                    const cx = PAD_L + step * (i + 0.5)
                    const x = cx - barW / 2
                    const inBrush = !liveBrush || (i >= liveBrush[0] && i <= liveBrush[1])
                    const opacity = inBrush ? 1 : 0.26

                    const totalH = (turn.totalInput / maxWater) * PLOT_H
                    const cachedTokens = Math.max(0, turn.totalInput - turn.uncachedInput)
                    const cachedH = (cachedTokens / maxWater) * PLOT_H
                    const uncachedH = Math.max(0, totalH - cachedH)
                    const yTop = PAD_T + PLOT_H - totalH
                    const isSelected = turn.node.id === rightTargetId || turn.node.id === leftTargetId

                    return (
                      <g key={turn.node.id} opacity={opacity}>
                        {turn.isCompactAfter && (
                          <g>
                            <line
                              x1={PAD_L + step * i}
                              y1={PAD_T - 8}
                              x2={PAD_L + step * i}
                              y2={PAD_T + PLOT_H}
                              stroke="#7c3aed"
                              strokeWidth={1.6}
                              strokeDasharray="4 3"
                            />
                            <text x={PAD_L + step * i + 3} y={PAD_T + 8} fontSize={10} fontWeight={600} fill="#7c3aed">
                              E{turn.epoch}
                            </text>
                          </g>
                        )}
                        {cachedH > 0 && (
                          <rect
                            x={x}
                            y={PAD_T + PLOT_H - cachedH}
                            width={barW}
                            height={cachedH}
                            fill="#3b82f6"
                            rx={barW > 5 ? 1.5 : 0}
                          />
                        )}
                        {uncachedH > 0 && (
                          <rect
                            x={x}
                            y={yTop}
                            width={barW}
                            height={uncachedH}
                            fill="#f59e0b"
                            rx={barW > 5 ? 1.5 : 0}
                          />
                        )}
                        {isSelected && (
                          <rect
                            x={x - 1.5}
                            y={Math.min(yTop, PAD_T + PLOT_H - 4) - 1.5}
                            width={barW + 3}
                            height={Math.max(4, totalH) + 3}
                            fill="none"
                            stroke="#0f172a"
                            strokeWidth={1.8}
                            rx={2}
                          />
                        )}
                        {(turn.node.has_user_turn || Boolean(turn.node.user_preview)) && (
                          <circle cx={cx} cy={PAD_T + PLOT_H + 8} r={2.4} fill="#1d45a8" />
                        )}
                      </g>
                    )
                  })}

                  {mainTurns.length > 1 && (
                    <path
                      d={mainTurns
                        .map((turn, i) => {
                          const cx = PAD_L + (PLOT_W / mainTurns.length) * (i + 0.5)
                          const hr = turn.hitRate ?? 0
                          const cy = PAD_T + PLOT_H * (1 - hr)
                          return `${i === 0 ? 'M' : 'L'}${cx.toFixed(1)},${cy.toFixed(1)}`
                        })
                        .join(' ')}
                      fill="none"
                      stroke="#10b981"
                      strokeWidth={1.8}
                      pointerEvents="none"
                    />
                  )}
                  {mainTurns.map((turn, i) => {
                    if (turn.hitRate === null) return null
                    const cx = PAD_L + (PLOT_W / mainTurns.length) * (i + 0.5)
                    const cy = PAD_T + PLOT_H * (1 - turn.hitRate)
                    if (turn.isCacheCliff || (i > 0 && turn.isZeroOrCliff)) {
                      return (
                        <circle
                          key={`pt-${turn.node.id}`}
                          cx={cx}
                          cy={cy}
                          r={4.5}
                          fill="#ef4444"
                          stroke="#fff"
                          strokeWidth={1.5}
                        />
                      )
                    }
                    return mainTurns.length <= 80 ? (
                      <circle key={`pt-${turn.node.id}`} cx={cx} cy={cy} r={2.4} fill="#10b981" />
                    ) : null
                  })}

                  {/* X 轴稀疏标注（避免末尾标签与最后一个 stride 标签重叠） */}
                  {mainTurns.map((turn, i) => {
                    const last = mainTurns.length - 1
                    const stride = Math.max(1, Math.ceil(mainTurns.length / 9))
                    const isEnd = i === last
                    const isTick = i === 0 || (i % stride === 0 && last - i >= Math.ceil(stride * 0.65))
                    if (!isEnd && !isTick) return null
                    const cx = PAD_L + (PLOT_W / mainTurns.length) * (i + 0.5)
                    return (
                      <text
                        key={`xl-${turn.node.id}`}
                        x={cx}
                        y={CHART_H - 6}
                        textAnchor={isEnd && mainTurns.length > 15 ? 'end' : 'middle'}
                        fontSize={10.5}
                        fill="#6b7a90"
                        fontFamily="var(--font-mono)"
                      >
                        #{turn.node.id}
                      </text>
                    )
                  })}
                  {hoverIdx !== null && mainTurns[hoverIdx] && (() => {
                    const hcx = PAD_L + (PLOT_W / mainTurns.length) * (hoverIdx + 0.5)
                    return (
                      <line
                        x1={hcx}
                        y1={PAD_T}
                        x2={hcx}
                        y2={PAD_T + PLOT_H}
                        stroke="#0f172a"
                        strokeWidth={1.1}
                        strokeDasharray="3,2"
                        opacity={0.42}
                        pointerEvents="none"
                      />
                    )
                  })()}
                </svg>

                {hoverIdx !== null && mainTurns[hoverIdx] && (() => {
                  const ht = mainTurns[hoverIdx]
                  const qText = ht.node.user_preview ?? ht.questionPreview
                  const hcx = PAD_L + (PLOT_W / mainTurns.length) * (hoverIdx + 0.5)
                  const barPct = (hcx / CHART_W) * 100
                  const placeLeft = hoverIdx >= mainTurns.length / 2
                  const tipPosStyle = placeLeft
                    ? {
                        top: 4,
                        left: 'auto' as const,
                        right: `calc(${(100 - barPct).toFixed(2)}% + 14px)`,
                        maxWidth: 'min(285px, 44%)',
                      }
                    : {
                        top: 4,
                        right: 'auto' as const,
                        left: `calc(${barPct.toFixed(2)}% + 14px)`,
                        maxWidth: 'min(285px, 44%)',
                      }
                  return (
                    <div className="dash-tip analytics-floating-tip" style={tipPosStyle}>
                      <div className="dash-tip-title">
                        T{ht.turnIndex} · #{ht.node.id} · {timeLabel(ht.node.ts_ms)}
                        {ht.gapFromPrevMs !== null && ht.gapFromPrevMs >= 60_000
                          ? ` (+${humanSpanLabel(ht.gapFromPrevMs)})`
                          : ''}
                      </div>
                      {qText && (
                        <div className="analytics-tip-prompt">
                          💬 Q{ht.questionIndex}: {qText.slice(0, 64)}{qText.length > 64 ? '…' : ''}
                        </div>
                      )}
                      <div className="dash-tip-row">
                        <span>{modelLabel(ht.node.model)}</span>
                        <b>{durationLabel(ht.node.duration_ms)}</b>
                      </div>
                      <div className="dash-tip-row">
                        <span>{t('analytics.abTotalIn')}</span>
                        <b>{fmtTokens(ht.totalInput)}</b>
                      </div>
                      <div className="dash-tip-row">
                        <span>{t('calls.colCacheRead')}</span>
                        <b>{fmtTokens(ht.node.cache_read)} ({pctStr(ht.hitRate)})</b>
                      </div>
                    </div>
                  )
                })()}
              </div>
            )}

            {/* 自动阶段快捷选段胶囊（全段 / Epoch / 用户提问 Q1..Qn + 提问预览 & 0% 标记） */}
            {activePhases.length > 1 && (
              <div className="analytics-phase-bar">
                {activePhases.map((ph) => {
                  const isCurrent =
                    ph.kind === 'all'
                      ? liveBrush === null
                      : liveBrush !== null &&
                        liveBrush[0] === ph.startIndex &&
                        liveBrush[1] === ph.endIndex
                  const shortQ = ph.questionPreview
                    ? ph.questionPreview.slice(0, 18) + (ph.questionPreview.length > 18 ? '…' : '')
                    : ''
                  const pillEl = (
                    <button
                      type="button"
                      key={ph.key}
                      className={`analytics-phase-pill ${ph.kind} ${ph.startedZeroCache ? 'has-zero' : ''} ${isCurrent ? 'active' : ''}`}
                      onClick={() => {
                        setBrush(ph.kind === 'all' ? null : [ph.startIndex, ph.endIndex])
                        if (ph.kind === 'user_turn') focusTurn(ph.fromCallId)
                      }}
                    >
                      <span>
                        {ph.kind === 'all'
                          ? t('analytics.phaseAll', { count: ph.turnCount })
                          : shortQ
                            ? `${ph.label} · ${shortQ}`
                            : ph.label}
                      </span>
                      {ph.startedZeroCache && ph.kind === 'user_turn' && (
                        <em className="zero-dot" title="0% cache reset in this question">0%</em>
                      )}
                      {ph.kind !== 'all' && <small className="mono">#{ph.fromCallId}</small>}
                    </button>
                  )
                  return ph.questionPreview ? (
                    <Tooltip key={ph.key} title={`${ph.label} (#${ph.fromCallId}..#${ph.toCallId}): ${ph.questionPreview}`}>
                      {pillEl}
                    </Tooltip>
                  ) : (
                    pillEl
                  )
                })}
              </div>
            )}
          </section>

          {/* 选段五联核心指标卡 */}
          <section className="dash-cards analytics-kpi-grid">
            <div className="dash-card">
              <span>{t('analytics.cardStructure')}</span>
              <strong className="mono">{sliceMetrics.totalCalls}</strong>
              <em className="dash-card-note">
                {t('analytics.cardStructureSub', {
                  main: sliceMetrics.mainCalls,
                  sidecar: sliceMetrics.sidecarCalls,
                  tool: sliceMetrics.toolCallTurns,
                  final: sliceMetrics.finalAnswerTurns,
                })}
              </em>
            </div>

            <div className="dash-card">
              <span>{t('analytics.cardTokens')}</span>
              <strong className="mono">{fmtTokens(sliceMetrics.totalInput)}</strong>
              <em className="dash-card-note">
                {t('analytics.cardTokensSub', {
                  cache: fmtTokens(sliceMetrics.cacheRead),
                  fresh: fmtTokens(sliceMetrics.uncachedInput),
                  out: fmtTokens(sliceMetrics.totalOutput),
                })}
              </em>
            </div>

            <div className="dash-card">
              <span>{t('analytics.cardHitWeighted')}</span>
              <strong className="mono">{pctStr(sliceMetrics.weightedHitRate)}</strong>
              <em className="dash-card-note">
                {t('analytics.cardHitNote', { avg: pctStr(sliceMetrics.avgTurnHitRate) })}
              </em>
            </div>

            <div className="dash-card">
              <span>{t('analytics.cardLatency')}</span>
              <div style={{ display: 'flex', alignItems: 'baseline', gap: 8, flexWrap: 'wrap' }}>
                <strong className="mono">{humanSpanLabel(sliceMetrics.activeWorkMs)}</strong>
                <small className="mono" style={{ fontSize: 11.5, color: 'var(--text-dim)', fontWeight: 500 }}>
                  {t('analytics.cardLatencySpanTag', { span: humanSpanLabel(sliceMetrics.wallClockMs) })}
                </small>
              </div>
              <Tooltip
                title={`API ${humanSpanLabel(sliceMetrics.activeApiSpanMs)} (${apiSharePct.toFixed(1)}%) · Tool ${humanSpanLabel(sliceMetrics.toolExecMs)} (${toolSharePct.toFixed(1)}%) · Idle ${humanSpanLabel(sliceMetrics.userIdleMs)} (${idleSharePct.toFixed(1)}%)`}
              >
                <div className="analytics-split-bar">
                  {sliceMetrics.activeApiSpanMs > 0 && (
                    <i style={{ width: `${apiSharePct}%`, minWidth: 4, background: '#3b82f6' }} />
                  )}
                  {sliceMetrics.toolExecMs > 0 && (
                    <i style={{ width: `${toolSharePct}%`, minWidth: 4, background: '#f59e0b' }} />
                  )}
                  {sliceMetrics.userIdleMs > 0 && (
                    <i style={{ width: `${idleSharePct}%`, minWidth: 3, background: '#cbd5e1' }} />
                  )}
                </div>
              </Tooltip>
              <em className="dash-card-note">
                {t('analytics.cardLatencySub', {
                  api: humanSpanLabel(sliceMetrics.apiCumulativeMs),
                  p50: durationLabel(sliceMetrics.p50DurationMs),
                  p95: durationLabel(sliceMetrics.p95DurationMs),
                })}
              </em>
              <em className="dash-card-note mono" style={{ marginTop: 2 }}>
                {t('analytics.cardLatencySubSplit', {
                  tool: humanSpanLabel(sliceMetrics.toolExecMs),
                  idle: humanSpanLabel(sliceMetrics.userIdleMs),
                })}
              </em>
            </div>

            <div className="dash-card">
              <span>{t('analytics.cardL3')}</span>
              <strong className="mono">
                {sliceMetrics.avgTtftMs !== null ? durationLabel(sliceMetrics.avgTtftMs) : '—'}
              </strong>
              <em className="dash-card-note">
                {sliceMetrics.l3TtftCount > 0 || sliceMetrics.connCoveredCount > 0
                  ? t('analytics.cardL3Sub', {
                      think: sliceMetrics.avgThinkingMs !== null ? durationLabel(sliceMetrics.avgThinkingMs) : '—',
                      tps: sliceMetrics.avgOutputTps !== null ? `${sliceMetrics.avgOutputTps.toFixed(1)}/s` : '—',
                      reuse: pctStr(sliceMetrics.connReuseRate),
                    })
                  : t('analytics.cardL3Legacy')}
              </em>
              {(sliceMetrics.l3TtftCount > 0 || sliceMetrics.abortedCalls > 0) && (
                <em className="dash-card-note mono" style={{ marginTop: 3 }}>
                  {t('analytics.cardL3Coverage', {
                    covered: Math.max(sliceMetrics.l3TtftCount, sliceMetrics.connCoveredCount),
                    total: sliceMetrics.totalCalls,
                    client: sliceMetrics.abortClientCount,
                    upstream: sliceMetrics.abortUpstreamCount,
                    timeout: sliceMetrics.abortTimeoutCount,
                  })}
                </em>
              )}
            </div>
          </section>

          {/* A / B 双选段固定对比表 */}
          {pinnedSliceA && (
            <section className="dash-models analytics-ab-panel">
              <div className="panel-heading">
                <div className="panel-title">
                  <PushpinFilled style={{ color: '#2563eb' }} />
                  <h3>{t('analytics.abTitle')}</h3>
                </div>
                <Button size="small" type="text" onClick={() => setPinnedSliceA(null)}>
                  {t('analytics.clearPinA')}
                </Button>
              </div>
              <div className="analytics-ab-table-wrap">
                <table className="analytics-ab-table">
                  <thead>
                    <tr>
                      <th>{t('analytics.abMetric')}</th>
                      <th>A · {pinnedSliceA.label}</th>
                      <th>B · {sliceMetrics.label}</th>
                    </tr>
                  </thead>
                  <tbody>
                    <tr>
                      <td>{t('analytics.abCalls')}</td>
                      <td className="mono">{pinnedSliceA.totalCalls}</td>
                      <td className="mono">{sliceMetrics.totalCalls}</td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abTotalIn')}</td>
                      <td className="mono">{fmtTokens(pinnedSliceA.totalInput)}</td>
                      <td className="mono">{fmtTokens(sliceMetrics.totalInput)}</td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abUncachedPerTurn')}</td>
                      <td className="mono">{fmtTokens(Math.round(pinnedSliceA.uncachedInput / Math.max(1, pinnedSliceA.totalCalls)))}</td>
                      <td className="mono">{fmtTokens(Math.round(sliceMetrics.uncachedInput / Math.max(1, sliceMetrics.totalCalls)))}</td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abHitRate')}</td>
                      <td className="mono">{pctStr(pinnedSliceA.weightedHitRate)}</td>
                      <td className="mono">{pctStr(sliceMetrics.weightedHitRate)}</td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abWallClock')}</td>
                      <td className="mono">
                        {humanSpanLabel(pinnedSliceA.activeWorkMs)} ({humanSpanLabel(pinnedSliceA.activeApiSpanMs)} + {humanSpanLabel(pinnedSliceA.toolExecMs)} / {humanSpanLabel(pinnedSliceA.wallClockMs)})
                      </td>
                      <td className="mono">
                        {humanSpanLabel(sliceMetrics.activeWorkMs)} ({humanSpanLabel(sliceMetrics.activeApiSpanMs)} + {humanSpanLabel(sliceMetrics.toolExecMs)} / {humanSpanLabel(sliceMetrics.wallClockMs)})
                      </td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abAvgApi')}</td>
                      <td className="mono">{durationLabel(pinnedSliceA.avgDurationMs)}</td>
                      <td className="mono">{durationLabel(sliceMetrics.avgDurationMs)}</td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abTtftTps')}</td>
                      <td className="mono">
                        {pinnedSliceA.avgTtftMs !== null ? durationLabel(pinnedSliceA.avgTtftMs) : '—'} / {pinnedSliceA.avgOutputTps !== null ? `${pinnedSliceA.avgOutputTps.toFixed(1)} tok/s` : '—'}
                      </td>
                      <td className="mono">
                        {sliceMetrics.avgTtftMs !== null ? durationLabel(sliceMetrics.avgTtftMs) : '—'} / {sliceMetrics.avgOutputTps !== null ? `${sliceMetrics.avgOutputTps.toFixed(1)} tok/s` : '—'}
                      </td>
                    </tr>
                    <tr>
                      <td>{t('analytics.abToolDensity')}</td>
                      <td className="mono">{pctStr(pinnedSliceA.totalCalls > 0 ? pinnedSliceA.toolCallTurns / pinnedSliceA.totalCalls : null)}</td>
                      <td className="mono">{pctStr(sliceMetrics.totalCalls > 0 ? sliceMetrics.toolCallTurns / sliceMetrics.totalCalls : null)}</td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </section>
          )}

          {/* 选段轮次与提问时间线明细表（一键筛选「缓存从 0% / 骤降」「用户提问轮」「分叉 /btw」「旁路」，点选看问答、勾选两轮对比） */}
          <section ref={turnsPanelRef} className="dash-models analytics-turns-panel">
            <div className="panel-heading" style={{ flexWrap: 'wrap', gap: 10 }}>
              <div className="panel-title">
                <MessageOutlined style={{ color: '#2563eb' }} />
                <h3>{t('analytics.turnsTableTitle')}</h3>
              </div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                {compareIds.length === 2 && (
                  <Button
                    size="small"
                    type={compareActive ? 'primary' : 'default'}
                    icon={<SwapOutlined />}
                    onClick={() => {
                      setCompareActive(!compareActive)
                      inspectorRef.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' })
                    }}
                  >
                    {compareActive
                      ? t('analytics.clearCompareBtn')
                      : t('analytics.compareTwoBtn', {
                          a: Math.min(...compareIds),
                          b: Math.max(...compareIds),
                        })}
                  </Button>
                )}
                <Segmented
                  size="small"
                  value={turnTab}
                  onChange={(v) => setTurnTab(v as typeof turnTab)}
                  options={[
                    { label: t('analytics.tabAllTurns', { count: slicedMainTurns.length }), value: 'all' },
                    { label: `⚡ ${t('analytics.tabZeroOrCliff', { count: zeroOrCliffTurns.length })}`, value: 'zero' },
                    { label: `💬 ${t('analytics.tabUserQuestions', { count: userQuestionTurns.length })}`, value: 'questions' },
                    ...(slicedBranches.length > 0
                      ? [{ label: t('analytics.tabBranchTurns', { count: slicedBranches.length }), value: 'branches' }]
                      : []),
                    ...(slicedSidecars.length > 0
                      ? [{ label: t('analytics.tabSidecarTurns', { count: slicedSidecars.length }), value: 'sidecars' }]
                      : []),
                    ...(compactBoundaryTurns.length > 0
                      ? [{ label: `🗜️ ${t('analytics.tabCompactTurns', { count: compactBoundaryTurns.length })}`, value: 'compacts' }]
                      : []),
                  ]}
                />
              </div>
            </div>

            <div className="analytics-ab-table-wrap">
              <table className="analytics-turns-table">
                <thead>
                  <tr>
                    <th style={{ width: 34 }} />
                    <th style={{ width: 112 }}>{t('analytics.colTurnId')}</th>
                    <th style={{ width: 150 }}>{t('analytics.colTimeGap')}</th>
                    <th>{t('analytics.colPromptAction')}</th>
                    <th style={{ width: 155, textAlign: 'right' }}>{t('analytics.colWaterCache')}</th>
                    <th style={{ width: 190 }}>{t('analytics.colHitReason')}</th>
                    <th style={{ width: 132, textAlign: 'right' }}>{t('analytics.colLatency')}</th>
                    <th style={{ width: 154 }}>{t('analytics.colActions')}</th>
                  </tr>
                </thead>
                <tbody>
                  {pagedTimelineTurns.map((turn) => {
                    const isFocused = turn.node.id === rightTargetId || turn.node.id === leftTargetId
                    const isChecked = compareIds.includes(turn.node.id)
                    const reasonTag = zeroReasonLabel(turn.zeroReason)
                    const cachedPart = Math.max(0, turn.totalInput - turn.uncachedInput)
                    const isLongGap = turn.gapFromPrevMs !== null && turn.gapFromPrevMs >= 5 * 60 * 1000
                    const directQ = turn.node.user_preview
                    const hitPctVal = turn.hitRate !== null ? turn.hitRate * 100 : null

                    return (
                      <tr
                        key={turn.node.id}
                        className={`${isFocused ? 'focused' : ''} ${turn.isZeroOrCliff ? 'zero-row' : ''} ${turn.role === 'branch' ? 'branch-row' : ''} ${turn.role === 'sidecar' ? 'sidecar-row' : ''}`}
                        onClick={() => focusTurn(turn.node.id, true)}
                      >
                        <td onClick={(e) => e.stopPropagation()}>
                          <Checkbox
                            checked={isChecked}
                            onChange={() => toggleCompareCheck(turn.node.id)}
                          />
                        </td>
                        <td className="mono">
                          {turn.role === 'branch' ? (
                            <>
                              <Tag color={turn.branchKind === 'btw' ? 'cyan' : 'orange'} style={{ marginInlineEnd: 4 }}>
                                {turn.branchKind === 'btw' ? t('analytics.branchBtwTag') : t('analytics.branchRetryTag')}
                              </Tag>
                              <span className="secondary">#{turn.node.id}</span>
                              {turn.forkFromCallId && (
                                <div className="cell-subtitle">
                                  {t('analytics.forkedFromTag', { id: turn.forkFromCallId })}
                                </div>
                              )}
                            </>
                          ) : turn.role === 'sidecar' ? (
                            <>
                              <Tag color="geekblue" style={{ marginInlineEnd: 4 }}>
                                {t('analytics.sidecarRowTag')}
                              </Tag>
                              <span className="secondary">#{turn.node.id}</span>
                              <div className="cell-subtitle" title={turn.node.model}>
                                {modelLabel(turn.node.model)}
                                {turn.node.causal_parent_id
                                  ? ` · ${t('analytics.triggeredFromTag', { id: turn.node.causal_parent_id })}`
                                  : ''}
                              </div>
                            </>
                          ) : (
                            <>
                              <strong>T{turn.turnIndex}</strong>
                              <span className="secondary"> · #{turn.node.id}</span>
                              {turn.epoch > 1 && <Tag color="purple" style={{ marginLeft: 4 }}>E{turn.epoch}</Tag>}
                            </>
                          )}
                        </td>
                        <td className="mono">
                          <div>{timeLabel(turn.node.ts_ms)}</div>
                          {turn.gapFromPrevMs !== null && turn.gapFromPrevMs >= 2_000 && (
                            <span className={isLongGap ? 'gap-pill warn' : 'gap-pill'}>
                              +{humanSpanLabel(turn.gapFromPrevMs)}
                            </span>
                          )}
                        </td>
                        <td>
                          {directQ ? (
                            <div className="turn-prompt-cell">
                              {turn.role === 'main' && (
                                <Tag color="blue" style={{ marginInlineEnd: 6 }}>Q{turn.questionIndex}</Tag>
                              )}
                              <span className="turn-prompt-text" title={directQ}>{directQ}</span>
                            </div>
                          ) : (
                            <div className="turn-tool-cell">
                              <span className="secondary">
                                <ToolOutlined /> {t('analytics.toolLoopLabel')}
                                {turn.node.tool_preview ? `: ${turn.node.tool_preview}` : ''}
                              </span>
                              {turn.questionPreview && (
                                <small className="turn-context-sub" title={turn.questionPreview}>
                                  ({t('analytics.underQuestion', { idx: turn.questionIndex })}: {turn.questionPreview.slice(0, 42)}{turn.questionPreview.length > 42 ? '…' : ''})
                                </small>
                              )}
                            </div>
                          )}
                          {(turn.spawnedChildIds && turn.spawnedChildIds.length > 0) || turn.forkCount > 1 ? (
                            <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap', marginTop: 4 }} onClick={(e) => e.stopPropagation()}>
                              {turn.spawnedChildIds?.map((cid) => {
                                const childIdx = activeRootSession?.childSessions.findIndex((c) => c.id === cid) ?? -1
                                return (
                                  <Tag
                                    key={cid}
                                    color="purple"
                                    style={{ cursor: 'pointer', marginInlineEnd: 0, fontSize: 11 }}
                                    onClick={() => {
                                      if (childIdx >= 0 && activeRootSession) {
                                        setActiveChildId(activeRootSession.childSessions[childIdx].id)
                                      }
                                    }}
                                  >
                                    {t('analytics.spawnedSubTag')}{childIdx >= 0 ? ` #${childIdx + 1}` : ''}
                                  </Tag>
                                )
                              })}
                              {turn.forkCount > 1 && slicedBranches.length > 0 && (
                                <Tag
                                  color="cyan"
                                  style={{ cursor: 'pointer', marginInlineEnd: 0, fontSize: 11 }}
                                  onClick={() => setTurnTab('branches')}
                                >
                                  ⑂ +{turn.forkCount - 1}
                                </Tag>
                              )}
                            </div>
                          ) : null}
                        </td>
                        <td className="mono" style={{ textAlign: 'right' }}>
                          <strong>{fmtTokens(turn.totalInput)}</strong>
                          <div className="cell-subtitle">
                            {fmtTokens(cachedPart)} / +{fmtTokens(turn.uncachedInput)}
                          </div>
                        </td>
                        <td>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                            <span
                              className={`mono hit-pill ${
                                hitPctVal === null
                                  ? ''
                                  : hitPctVal < 5
                                    ? 'zero'
                                    : turn.isCacheCliff
                                      ? 'cliff'
                                      : hitPctVal >= 75
                                        ? 'good'
                                        : ''
                              }`}
                            >
                              {pctStr(turn.hitRate)}
                            </span>
                            {reasonTag && (
                              <Tag color={reasonTag.color} style={{ marginInlineEnd: 0, fontSize: 11 }}>
                                {reasonTag.text}
                              </Tag>
                            )}
                          </div>
                        </td>
                        <td className="mono" style={{ textAlign: 'right', whiteSpace: 'nowrap' }}>
                          <div>{durationLabel(turn.node.duration_ms)}</div>
                          {turn.node.ttft_ms != null && (
                            <div className="cell-subtitle">TTFT {durationLabel(turn.node.ttft_ms)}</div>
                          )}
                        </td>
                        <td onClick={(e) => e.stopPropagation()} style={{ whiteSpace: 'nowrap' }}>
                          <div style={{ display: 'flex', gap: 4 }}>
                            <Button
                              size="small"
                              type={turn.node.id === rightTargetId ? 'primary' : 'default'}
                              ghost={turn.node.id === rightTargetId}
                              onClick={() => focusTurn(turn.node.id, true)}
                            >
                              {t('analytics.btnInspect')}
                            </Button>
                            <Button
                              size="small"
                              type="text"
                              icon={<ExportOutlined />}
                              onClick={() => onOpenCall(turn.node.id)}
                              title={t('analytics.openCallDrawer', { id: turn.node.id })}
                            >
                              {t('analytics.btnDrawer')}
                            </Button>
                          </div>
                        </td>
                      </tr>
                    )
                  })}
                </tbody>
              </table>
            </div>

            {filteredTimelineTurns.length > TURN_PAGE_SIZE && (
              <div style={{ display: 'flex', justifyContent: 'flex-end', marginTop: 12 }}>
                <Pagination
                  size="small"
                  current={turnPage}
                  pageSize={TURN_PAGE_SIZE}
                  total={filteredTimelineTurns.length}
                  showSizeChanger={false}
                  onChange={(p) => setTurnPage(p)}
                />
              </div>
            )}
          </section>

          {/* Compacting 经济性回本账卡片 */}
          {sliceCompacts.length > 0 && (
            <section className="dash-models analytics-compact-panel">
              <div className="panel-heading">
                <div className="panel-title">
                  <CompressOutlined style={{ color: '#7c3aed' }} />
                  <h3>{t('analytics.compactSectionTitle')}</h3>
                  <span className="count-badge">{sliceCompacts.length}</span>
                </div>
              </div>
              <div className="analytics-compact-grid">
                {sliceCompacts.map((c) => (
                  <div key={`${c.beforeCallId}-${c.afterCallId}`} className="analytics-compact-card">
                    <div className="acc-head">
                      <Tag color="purple">Epoch {c.fromEpoch} → {c.toEpoch}</Tag>
                      <Tag>{c.kind === 'summary_compact' ? t('analytics.compactSummaryKind') : t('analytics.compactPruneKind')}</Tag>
                      <span className="mono secondary" style={{ marginLeft: 'auto' }}>
                        <a
                          onClick={() => {
                            setCompareIds([c.beforeCallId, c.afterCallId])
                            setCompareActive(true)
                            inspectorRef.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' })
                          }}
                        >
                          #{c.beforeCallId} → #{c.afterCallId}
                        </a>
                      </span>
                    </div>
                    <div className="acc-main mono">
                      <strong>{fmtTokens(c.beforeTokens)} → {fmtTokens(c.afterTokens)}</strong>
                      <span>{t('analytics.compactRatio', { ratio: c.compressionRatio.toFixed(1), pct: c.releasedPct.toFixed(1) })}</span>
                    </div>
                    <div className="acc-meta">
                      <div>
                        {t('analytics.compactOverhead', {
                          sumIn: fmtTokens(c.summaryInputTokens),
                          sumOut: fmtTokens(c.summaryOutputTokens),
                          rebuild: fmtTokens(c.cacheRebuildTokens),
                        })}
                      </div>
                      <div>
                        <strong>{t('analytics.compactBreakEven', { turns: c.breakEvenTurns, ran: c.subsequentTurns })}</strong>
                        {' · '}
                        <span className={c.paidBack ? 'acc-paid' : 'acc-unpaid'}>
                          {c.paidBack
                            ? `✅ ${t('analytics.compactPaid', { saved: fmtTokens(c.grossCacheSaved) })}`
                            : `⚠️ ${t('analytics.compactUnpaid')}`}
                        </span>
                      </div>
                    </div>
                  </div>
                ))}
              </div>
            </section>
          )}

          {/* 单轮 / 双轮问答详情与缓存归零首变块检视器（全宽展开，直接看清问了什么 + 前后块 Diff） */}
          <section ref={inspectorRef} className="dash-models analytics-inspector-panel">
            <div className="panel-heading" style={{ flexWrap: 'wrap', gap: 10 }}>
              <div className="panel-title">
                <ThunderboltOutlined style={{ color: '#ef4444' }} />
                <h3>
                  {comparePair
                    ? t('analytics.compareTitle', {
                        a: comparePair[0].node.id,
                        b: comparePair[1].node.id,
                      })
                    : t('analytics.diagTitle')}
                </h3>
              </div>

              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                {!comparePair && prevTurnInMain && (
                  <Button
                    size="small"
                    icon={<LeftOutlined />}
                    onClick={() => focusTurn(prevTurnInMain.node.id)}
                  >
                    {t('analytics.prevTurnBtn', { id: prevTurnInMain.node.id })}
                  </Button>
                )}
                {!comparePair && nextTurnInMain && (
                  <Button
                    size="small"
                    onClick={() => focusTurn(nextTurnInMain.node.id)}
                  >
                    {t('analytics.nextTurnBtn', { id: nextTurnInMain.node.id })} <RightOutlined />
                  </Button>
                )}
                {!comparePair && prevTurnInMain && inspectedTurn && (
                  <Button
                    size="small"
                    icon={<SwapOutlined />}
                    onClick={() => {
                      setCompareIds([prevTurnInMain.node.id, inspectedTurn.node.id])
                      setCompareActive(true)
                    }}
                  >
                    {t('analytics.comparePrevBtn', { id: prevTurnInMain.node.id })}
                  </Button>
                )}
                {comparePair && (
                  <Button
                    size="small"
                    onClick={() => {
                      setCompareActive(false)
                      setCompareIds([])
                    }}
                  >
                    {t('analytics.clearCompareBtn')}
                  </Button>
                )}
                {rightTargetId && (
                  <Button
                    size="small"
                    type="primary"
                    icon={<ExportOutlined />}
                    onClick={() => onOpenCall(rightTargetId)}
                  >
                    {t('analytics.openCallDrawer', { id: rightTargetId })}
                  </Button>
                )}
              </div>
            </div>

            {!inspectedTurn && !comparePair ? (
              <p className="panel-hint">{t('analytics.diagHint')}</p>
            ) : (
              <div className="analytics-diag-body">
                {/* 缓存首变块或 TTL 诊断结果 */}
                {diffLoading ? (
                  <div><Spin size="small" /></div>
                ) : cacheDiff ? (
                  <div className="analytics-diff-box">
                    <div className="adb-reason">
                      {cacheDiff.reason === 'prefix_mutated' && (
                        <Alert
                          type="warning"
                          showIcon
                          title={t('analytics.diffReasonMutated', {
                            idx: cacheDiff.first_diff_index ?? 0,
                            type: cacheDiff.block_type ?? '',
                          })}
                        />
                      )}
                      {cacheDiff.reason === 'ttl_expired' && (
                        <Alert
                          type="info"
                          showIcon
                          title={t('analytics.diffReasonTtl', {
                            gap: humanSpanLabel(cacheDiff.gap_ms ?? 0),
                          })}
                        />
                      )}
                      {cacheDiff.reason === 'model_switched' && (
                        <Alert
                          type="warning"
                          showIcon
                          title={t('analytics.diffReasonModel', {
                            before: cacheDiff.before_model ?? '',
                            after: cacheDiff.after_model,
                          })}
                        />
                      )}
                      {cacheDiff.reason === 'cache_miss_unmutated' && (
                        <Alert
                          type="success"
                          showIcon
                          title={t('analytics.diffReasonUnmutated', {
                            count: cacheDiff.shared_prefix_blocks,
                            gap: humanSpanLabel(cacheDiff.gap_ms ?? 0),
                          })}
                        />
                      )}
                      {cacheDiff.reason === 'no_parent' && (
                        <Alert type="info" showIcon title={t('analytics.diffReasonNoParent')} />
                      )}
                    </div>

                    {cacheDiff.reason === 'prefix_mutated' &&
                      cacheDiff.before_id &&
                      cacheDiff.after_id && (
                        <BlockTextDiffPanel
                          beforeCallId={cacheDiff.parent_call_id ?? '?'}
                          afterCallId={cacheDiff.call_id}
                          beforeBlockId={cacheDiff.before_id}
                          afterBlockId={cacheDiff.after_id}
                          fallbackBefore={cacheDiff.before_preview}
                          fallbackAfter={cacheDiff.after_preview}
                          loadBlob={loadBlobCached}
                        />
                      )}
                  </div>
                ) : null}

                {/* 单轮问答检视 vs 双轮全量上下文序列并排对齐对比 */}
                {contentLoading ? (
                  <div style={{ padding: '14px 0' }}><Spin size="small" /></div>
                ) : comparePair ? (
                  compareLeftSeq && compareRightSeq ? (
                    <CompareAlignedSequencePanel
                      leftTurn={comparePair[0]}
                      rightTurn={comparePair[1]}
                      leftSeq={compareLeftSeq}
                      rightSeq={compareRightSeq}
                      loadBlob={loadBlobCached}
                      onOpenCall={onOpenCall}
                      onPreviewBlock={(blk, cid) =>
                        void openHeavyBlobPreview({
                          content_id: blk.content_id,
                          type_prefix: blk.block_type,
                          bytes: blk.bytes,
                          introduced_at_call_id: cid,
                          preview: blk.preview,
                        })
                      }
                    />
                  ) : (
                    <div className="analytics-compare-two-grid">
                      {[
                        { turn: comparePair[0], content: compareLeftContent },
                        { turn: comparePair[1], content: inspectedContent },
                      ].map(({ turn, content }) => (
                        <div key={turn.node.id} className="analytics-compare-col">
                          <div className="adb-summary mono">
                            <strong>T{turn.turnIndex} · #{turn.node.id}</strong>
                            <span>{timeLabel(turn.node.ts_ms)}</span>
                            {turn.gapFromPrevMs !== null && turn.gapFromPrevMs >= 2_000 && (
                              <Tag color={turn.gapFromPrevMs >= 300_000 ? 'orange' : 'default'}>
                                +{humanSpanLabel(turn.gapFromPrevMs)}
                              </Tag>
                            )}
                            <span>In {fmtTokens(turn.totalInput)}</span>
                            <span>Hit {pctStr(turn.hitRate)}</span>
                            <span>{durationLabel(turn.node.duration_ms)}</span>
                            <Button
                              size="small"
                              type="link"
                              style={{ marginLeft: 'auto', paddingInline: 4 }}
                              onClick={() => onOpenCall(turn.node.id)}
                            >
                              #{turn.node.id} ↗
                            </Button>
                          </div>
                          {renderDigestBox(turn, content)}
                        </div>
                      ))}
                    </div>
                  )
                ) : inspectedTurn ? (
                  <>
                    <div className="adb-summary mono">
                      <strong>T{inspectedTurn.turnIndex} · #{inspectedTurn.node.id}</strong>
                      <span>{timeLabel(inspectedTurn.node.ts_ms)}</span>
                      {inspectedTurn.gapFromPrevMs !== null && inspectedTurn.gapFromPrevMs >= 2_000 && (
                        <Tag color={inspectedTurn.gapFromPrevMs >= 300_000 ? 'orange' : 'default'}>
                          +{humanSpanLabel(inspectedTurn.gapFromPrevMs)}
                        </Tag>
                      )}
                      <span>{modelLabel(inspectedTurn.node.model)}</span>
                      <span>In {fmtTokens(inspectedTurn.totalInput)}</span>
                      <span>Hit {pctStr(inspectedTurn.hitRate)}</span>
                      <span>{durationLabel(inspectedTurn.node.duration_ms)}</span>
                      {inspectedTurn.node.ttft_ms != null && (
                        <span>TTFT {durationLabel(inspectedTurn.node.ttft_ms)}</span>
                      )}
                      {inspectedTurn.node.abort_source && (
                        <Tag color="warning">{inspectedTurn.node.abort_source}</Tag>
                      )}
                    </div>
                    {renderDigestBox(inspectedTurn, inspectedContent)}
                  </>
                ) : null}
              </div>
            )}
          </section>

          {/* 选段 Blob 6 类体积构成解剖与 Top 重块 */}
          <section className="dash-models">
            <div className="panel-heading">
              <div className="panel-title">
                <FileTextOutlined />
                <h3>{t('analytics.anatomyTitle')}</h3>
              </div>
              {anatomyLoading && <Spin size="small" />}
            </div>
            {!anatomy || anatomy.total_delta_bytes === 0 ? (
              <p className="panel-hint">{t('analytics.anatomyEmpty')}</p>
            ) : (
              <>
                <p className="panel-hint" style={{ marginTop: 0, marginBottom: 10 }}>
                  {t('analytics.anatomyMeta', {
                    bytes: fmtBytes(anatomy.total_delta_bytes),
                    blocks: anatomy.total_delta_blocks,
                    inhBytes: fmtBytes(anatomy.inherited_prefix_bytes),
                    inhBlocks: anatomy.inherited_prefix_blocks,
                  })}
                </p>
                <div className="analytics-byte-bar">
                  {anatomy.by_type
                    .filter((x) => x.bytes > 0)
                    .map((item) => {
                      const pct = (item.bytes / anatomy.total_delta_bytes) * 100
                      const meta = TYPE_META[item.type_prefix] ?? TYPE_META.rw_
                      return (
                        <Tooltip
                          key={item.type_prefix}
                          title={`${t(meta.labelKey)} (${item.type_prefix}): ${fmtBytes(item.bytes)} · ${item.count} blocks (${pct.toFixed(1)}%)`}
                        >
                          <i style={{ width: `${Math.max(1.5, pct)}%`, background: meta.color }} />
                        </Tooltip>
                      )
                    })}
                </div>
                <div className="dash-legend" style={{ marginTop: 10, marginBottom: 14 }}>
                  {anatomy.by_type
                    .filter((x) => x.bytes > 0)
                    .map((item) => {
                      const meta = TYPE_META[item.type_prefix] ?? TYPE_META.rw_
                      return (
                        <span key={item.type_prefix} className="dash-legend-item mono">
                          <i className="dash-swatch" style={{ background: meta.color }} />
                          {t(meta.labelKey)} {fmtBytes(item.bytes)}
                        </span>
                      )
                    })}
                </div>

                {anatomy.top_heavy_blobs.length > 0 && (
                  <div className="analytics-heavy-list">
                    <div className="analytics-subhead">{t('analytics.topHeavyTitle')}</div>
                    <div className="analytics-heavy-grid">
                      {anatomy.top_heavy_blobs.slice(0, 6).map((hb) => {
                        const meta = TYPE_META[hb.type_prefix] ?? TYPE_META.rw_
                        return (
                          <div key={hb.content_id} className="analytics-heavy-item">
                            <div className="ahi-top">
                              <Tag color={meta.color} style={{ marginInlineEnd: 0 }}>
                                {t(meta.labelKey)}
                              </Tag>
                              <strong className="mono">{fmtBytes(hb.bytes)}</strong>
                              <a
                                className="mono"
                                onClick={() => {
                                  focusTurn(hb.introduced_at_call_id, true)
                                }}
                              >
                                {t('analytics.introducedAt', { id: hb.introduced_at_call_id })}
                              </a>
                              <Button
                                size="small"
                                type="link"
                                icon={<EyeOutlined />}
                                style={{ marginLeft: 'auto', paddingInline: 4 }}
                                onClick={() => void openHeavyBlobPreview(hb)}
                              >
                                {t('analytics.previewBlob')}
                              </Button>
                            </div>
                            {hb.preview && <div className="ahi-preview mono">{hb.preview}</div>}
                          </div>
                        )
                      })}
                    </div>
                  </div>
                )}
              </>
            )}
          </section>
        </>
      )}

      <Modal
        open={Boolean(editingSession)}
        onCancel={() => setEditingSession(null)}
        onOk={commitEditSession}
        okText={t('common.saveAndApply')}
        cancelText={t('common.cancel')}
        width={520}
        title={
          editingSession
            ? t('analytics.editModalTitle', {
                min: editingSession.session.minCallId,
                max: editingSession.session.maxCallId,
              })
            : ''
        }
      >
        {editingSession && (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 14, paddingTop: 6 }}>
            <div>
              <div style={{ fontSize: 13, fontWeight: 550, marginBottom: 6 }}>
                {t('analytics.fieldCustomLabel')}
              </div>
              <Input
                allowClear
                maxLength={80}
                placeholder={t('analytics.fieldCustomLabelPlaceholder')}
                value={editingSession.label}
                onChange={(e) =>
                  setEditingSession({ ...editingSession, label: e.target.value })
                }
                onPressEnter={commitEditSession}
              />
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginTop: 6 }}>
                {editingSession.session.lastPrompt && (
                  <Button
                    size="small"
                    type="dashed"
                    onClick={() =>
                      setEditingSession({
                        ...editingSession,
                        label: editingSession.session.lastPrompt!.slice(0, 60),
                      })
                    }
                  >
                    {t('analytics.fillFromLast')}
                  </Button>
                )}
                {editingSession.session.firstPrompt && (
                  <Button
                    size="small"
                    type="dashed"
                    onClick={() =>
                      setEditingSession({
                        ...editingSession,
                        label: editingSession.session.firstPrompt!.slice(0, 60),
                      })
                    }
                  >
                    {t('analytics.fillFromFirst')}
                  </Button>
                )}
                {editingSession.label && (
                  <Button
                    size="small"
                    type="text"
                    onClick={() => setEditingSession({ ...editingSession, label: '' })}
                  >
                    {t('analytics.clearCustomLabel')}
                  </Button>
                )}
              </div>
            </div>

            <div>
              <div style={{ fontSize: 13, fontWeight: 550, marginBottom: 6 }}>
                {t('analytics.fieldCustomTags')}
              </div>
              <Select
                mode="tags"
                allowClear
                style={{ width: '100%' }}
                placeholder={t('analytics.fieldCustomTagsPlaceholder')}
                value={editingSession.tags}
                options={allKnownTags}
                onChange={(vals) =>
                  setEditingSession({ ...editingSession, tags: vals })
                }
              />
            </div>

            <label className="analytics-switch-label">
              <Switch
                size="small"
                checked={editingSession.pinned}
                onChange={(chk) =>
                  setEditingSession({ ...editingSession, pinned: chk })
                }
              />
              <span>{t('analytics.fieldPinnedSwitch')}</span>
            </label>
          </div>
        )}
      </Modal>

      <Modal
        open={Boolean(previewBlob)}
        onCancel={() => setPreviewBlob(null)}
        footer={null}
        width="min(780px, 92vw)"
        title={
          previewBlob
            ? t('analytics.blobModalTitle', {
                id: previewBlob.blob.content_id.slice(0, 20),
                size: fmtBytes(previewBlob.blob.bytes),
              })
            : ''
        }
      >
        {previewBlob?.loading ? (
          <div className="center"><Spin /></div>
        ) : (
          <pre className="json-view" style={{ maxHeight: '62vh' }}>
            {previewBlob?.text}
          </pre>
        )}
      </Modal>
    </div>
  )
}
