import { useMemo, useRef, useState } from 'react'
import { Button, Empty, Input, Select, Tag, Tooltip } from 'antd'
import {
  BulbOutlined, CaretRightOutlined, ClockCircleOutlined, CopyOutlined,
  DownOutlined, ExportOutlined, FileDoneOutlined, FunctionOutlined,
  RobotOutlined, SearchOutlined, SettingOutlined, ToolOutlined, UpOutlined,
  UserOutlined,
} from '@ant-design/icons'
import type { CallContent, DeltaItem, PrevPointer } from './types'
import type { CallDetail } from './types'
import { fetchCallContent } from './api'
import { fmtTokens } from './display'

/**
 * 「内容」页签（v6 · 64/65 号）：
 * - delta 项 + response 读时映射项，按"自然问答"分组渲染（ur_ = 轮次分界）
 * - "回答上一轮"（回显）默认折叠
 * - 65 号：沿 prev 指针增量回溯链上前文（点一次走一个节点）
 */

// ――― 类型元数据（图标 / 标签 / 色） ―――

interface TypeMeta { label: string; color: string; icon: React.ReactNode }

const TYPE_META: Record<string, TypeMeta> = {
  sy_: { label: 'System', color: 'purple', icon: <SettingOutlined /> },
  tl_: { label: '工具定义', color: 'cyan', icon: <ToolOutlined /> },
  ur_: { label: '用户', color: 'blue', icon: <UserOutlined /> },
  tr_: { label: '工具结果', color: 'orange', icon: <FileDoneOutlined /> },
  tc_: { label: '工具调用', color: 'geekblue', icon: <FunctionOutlined /> },
  rs_: { label: '助手', color: 'green', icon: <RobotOutlined /> },
  th_: { label: '思维链', color: 'magenta', icon: <BulbOutlined /> },
  rw_: { label: '原始', color: 'default', icon: <FileDoneOutlined /> },
  gf_: { label: '生成文件', color: 'gold', icon: <FileDoneOutlined /> },
}

const typeMeta = (t: string): TypeMeta =>
  TYPE_META[t] ?? { label: t, color: 'default', icon: <FileDoneOutlined /> }

/** 类型过滤选项（多选组合；空选 = 全部）——按使用频率排序 */
const TYPE_FILTERS: { value: string; label: string }[] = [
  { value: 'ur_', label: '用户' },
  { value: 'rs_', label: '大模型回复' },
  { value: 'th_', label: '思维链' },
  { value: 'tc_', label: '工具调用' },
  { value: 'tr_', label: '工具结果' },
  { value: 'sy_', label: 'System' },
  { value: 'tl_', label: '工具定义' },
  { value: 'rw_', label: '原始' },
  { value: 'gf_', label: '生成文件' },
]

// ――― 长文本折叠 ―――

const LONG = 400

function LongText({ text, tone }: { text: string; tone?: 'think' }) {
  const [open, setOpen] = useState(false)
  const fold = !open && text.length > LONG
  return (
    <div>
      <pre className="lis-text" style={{
        margin: 0, fontSize: 12.5, lineHeight: 1.65, whiteSpace: 'pre-wrap', wordBreak: 'break-word',
        background: tone === 'think' ? 'rgba(114,46,209,.05)' : 'rgba(0,0,0,.03)',
        border: tone === 'think' ? '1px dashed rgba(114,46,209,.25)' : 'none',
        borderRadius: 8, padding: '8px 10px',
        fontFamily: tone === 'think' ? 'inherit' : 'SF Mono, Menlo, monospace',
        fontStyle: tone === 'think' ? 'italic' : 'normal',
        color: tone === 'think' ? 'rgba(0,0,0,.65)' : undefined,
      }}>
        {fold ? text.slice(0, LONG) + '…' : text}
      </pre>
      {text.length > LONG && (
        <Button type="link" size="small" onClick={() => setOpen(!open)}>
          {open ? '收起' : `展开全文（${text.length.toLocaleString()} 字符）`}
        </Button>
      )}
    </div>
  )
}

// ――― 单项卡片 ―――

/** 提取 tc_/tr_ 的函数名、gf_ 的文件名做元信息行 */
function itemMeta(item: DeltaItem): string {
  try {
    const v = JSON.parse(item.content)
    if (item.type === 'tc_') return v.functionCall?.name ?? v.name ?? v.function?.name ?? ''
    if (item.type === 'tr_') return v.functionResponse?.name ?? ''
    if (item.type === 'gf_') return v.name ?? ''
  } catch { /* 非 JSON 原样 */ }
  return ''
}

function ItemView({ item }: { item: DeltaItem }) {
  const meta = typeMeta(item.type)
  let content = item.content
  if (item.type === 'gf_') {
    // 生成文件（108 号）：卡片正文是文件本体，文件名/类型放在元信息行
    try { content = JSON.parse(content).content ?? content } catch { /* 读不到 blob 时的提示行，原样 */ }
  } else if (item.type === 'tc_' || item.type === 'tr_' || item.type === 'tl_') {
    // tc_/tr_/tl_ 的 JSON 美化；纯文本（rs_/th_ 字符串）不动
    try {
      content = JSON.stringify(JSON.parse(item.content), null, 2)
    } catch { /* 不是 JSON，原样显示 */ }
  } else {
    try {
      const parsed = JSON.parse(content)
      if (typeof parsed !== 'string') content = JSON.stringify(parsed, null, 2)
      else content = parsed // JSON 字符串字面量 → 解一层
    } catch { /* 纯文本 */ }
  }
  const name = itemMeta(item)
  return (
    <div className="lis-item" style={{
      marginBottom: 10, padding: '8px 10px', borderRadius: 8,
      background: 'rgba(0,0,0,.015)', border: '1px solid rgba(0,0,0,.06)',
      borderLeft: `3px solid ${accentOf(item.type)}`,
    }}>
      <div style={{ display: 'flex', alignItems: 'center', gap: 8, marginBottom: content ? 5 : 0, flexWrap: 'wrap' }}>
        <Tag color={meta.color} style={{ marginInlineEnd: 0 }}>{meta.icon}&nbsp;{meta.label}</Tag>
        {name && <span className="lis-item-name mono">{name}</span>}
        {item.source === 'response' && (
          <Tooltip title="来自本调用响应的映射（64 号：读时算，不落库）">
            <Tag style={{ marginInlineEnd: 0 }} color="success">本轮回答</Tag>
          </Tooltip>
        )}
        <span style={{ flex: 1 }} />
        <Tooltip title="复制内容">
          <Button type="text" size="small" icon={<CopyOutlined />}
                  onClick={() => void navigator.clipboard?.writeText(item.type === 'gf_' ? content : item.content)} />
        </Tooltip>
      </div>
      {content && <LongText text={content} tone={item.type === 'th_' ? 'think' : undefined} />}
    </div>
  )
}

/** 类型 → 左侧色条 */
function accentOf(type: string): string {
  switch (type) {
    case 'ur_': return '#1677ff'
    case 'rs_': return '#52c41a'
    case 'th_': return '#722ed1'
    case 'tc_': return '#2f54eb'
    case 'tr_': return '#fa8c16'
    case 'sy_': return '#722ed1'
    case 'tl_': return '#13c2c2'
    case 'gf_': return '#faad14'
    default: return '#d9d9d9'
  }
}

// ――― 分组（64 号 §三） ―――

interface QAGroups {
  /** ur_ 之前的回显项（上一轮回答）；全 sy_/tl_ 时改标签为"上下文" */
  prevTurn: DeltaItem[]
  user: DeltaItem | null
  /** ur_ 之后的 delta 项 + response 映射项 */
  current: DeltaItem[]
}

function groupItems(items: DeltaItem[]): QAGroups {
  const delta = items.filter(i => i.source !== 'response')
  const resp = items.filter(i => i.source === 'response')
  const firstUr = delta.findIndex(i => i.type === 'ur_')
  if (firstUr > 0) {
    return {
      prevTurn: delta.slice(0, firstUr),
      user: delta[firstUr],
      current: [...delta.slice(firstUr + 1), ...resp],
    }
  }
  // 无 ur_（工具循环）或 ur_ 在首位 → 全部本轮
  return { prevTurn: [], user: firstUr === 0 ? delta[0] : null, current: firstUr === 0 ? [...delta.slice(1), ...resp] : [...delta, ...resp] }
}

/** prevTurn 全是 sy_/tl_ → 标签"上下文"（链根调用的 system/工具定义） */
function prevTurnLabel(items: DeltaItem[]): string {
  return items.every(i => i.type === 'sy_' || i.type === 'tl_') ? '上下文 · System / 工具' : '回答上一轮（回显）'
}

// ――― 分组卡片 ―――

function Section({ title, icon, count, defaultCollapsed, accent, children }: {
  title: string; icon: React.ReactNode; count: number
  defaultCollapsed?: boolean; accent: string; children: React.ReactNode
}) {
  const [open, setOpen] = useState(!defaultCollapsed)
  return (
    <section style={{ marginBottom: 10, borderRadius: 10, border: '1px solid rgba(0,0,0,.08)', overflow: 'hidden' }}>
      <div
        role="button" tabIndex={0} onClick={() => setOpen(o => !o)}
        onKeyDown={e => { if (e.key === 'Enter' || e.key === ' ') setOpen(o => !o) }}
        style={{
          display: 'flex', alignItems: 'center', gap: 8, padding: '7px 12px', cursor: 'pointer',
          background: `linear-gradient(90deg, ${accent}14, transparent 60%)`,
          borderBottom: open ? '1px solid rgba(0,0,0,.06)' : 'none', userSelect: 'none',
        }}>
        <span style={{ color: accent, fontSize: 14 }}>{icon}</span>
        <strong style={{ fontSize: 13 }}>{title}</strong>
        {count > 0 && <span style={{ fontSize: 12, color: '#888' }}>{count} 项</span>}
        <span style={{ flex: 1 }} />
        <span style={{ fontSize: 11, color: '#999', transform: open ? 'rotate(90deg)' : 'none', transition: 'transform .15s' }}>
          <CaretRightOutlined />
        </span>
      </div>
      {open && <div style={{ padding: '10px 12px 2px' }}>{children}</div>}
    </section>
  )
}

// ――― 65 号：上文回溯组 ―――

interface ContextGroup { row: PrevPointer; items: DeltaItem[] }

function fmtTime(tsMs: number): string {
  const d = new Date(tsMs)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
}

/** 64 号问答分组主体（主视图与回溯组共用同一渲染规则） */
function QaBody({ items, match }: {
  items: DeltaItem[]; match: (i: DeltaItem) => boolean
}) {
  const g = useMemo(() => groupItems(items), [items])
  const prevTurn = g.prevTurn.filter(match)
  const hasUser = !!g.user && match(g.user)
  const current = g.current.filter(match)
  const showPrevTurn = prevTurn.length > 0
  // 空分组不渲染壳（类型过滤/搜索可能筛空——外层有"无匹配"提示兜底）
  const showCurrent = current.length > 0
  if (items.length === 0) return <p style={{ color: '#999', margin: '4px 0' }}>（无 delta 内容）</p>
  return <>
    {showPrevTurn && (
      <Section title={prevTurnLabel(g.prevTurn)} icon={<ClockCircleOutlined />}
               count={g.prevTurn.length} defaultCollapsed accent="#8c8c8c">
        {prevTurn.map((item, i) => <ItemView key={`pt-${i}`} item={item} />)}
      </Section>
    )}
    {hasUser && g.user && (
      <Section title="用户提问" icon={<UserOutlined />} count={1} accent="#1677ff">
        <ItemView item={g.user} />
      </Section>
    )}
    {showCurrent && (
      <Section title="本轮 · 工具执行与回答" icon={<RobotOutlined />}
               count={g.current.length} accent="#52c41a">
        {current.map((item, i) => <ItemView key={`cur-${i}`} item={item} />)}
      </Section>
    )}
  </>
}

/** 链节点单元（66 号重构）：一个节点的 delta[] = 头部 + 问答分组体。
 *  回溯的上文节点和本调用节点同构，只差变体（虚线灰 / 实线蓝）。 */
interface ChainNode {
  label: string
  rowId: number
  model?: string
  tsMs?: number
  itemCount: number
  via?: 'chain_id' | 'chain_m1' | 'prefix'
  /** 用量三件套（首页卡片同口径；仅上文节点显示——本调用在抽屉上方四卡里） */
  usage?: { input_tokens: number; output_tokens: number; cache_read: number }
  current?: boolean
  items: DeltaItem[]
}

/** 用量摘要：输入用量（含缓存）/ 输出用量 / 缓存命中%——与首页 Metrics 同口径。
 *  字段兜底：旧响应/窗口期数据缺字段时按 0 展示，不炸页面。 */
function usageBadge(u: { input_tokens?: number; output_tokens?: number; cache_read?: number }) {
  const input = u.input_tokens ?? 0
  const output = u.output_tokens ?? 0
  const cache = u.cache_read ?? 0
  const totalIn = input + cache
  const hit = totalIn > 0 ? (cache / totalIn) * 100 : null
  return (
    <Tooltip title={`输入用量 = 新读 ${fmtTokens(input)} + 缓存读取 ${fmtTokens(cache)}；命中 = 缓存读取 / 输入用量`}>
      <span className="mono" style={{ fontSize: 11.5, color: '#8c8c8c' }}>
        ↑{fmtTokens(totalIn)} ↓{fmtTokens(output)}
        {hit !== null && ` · 命中${hit.toFixed(2)}%`}
      </span>
    </Tooltip>
  )
}

function ChainNodeView({ node, match, onOpenCall }: {
  node: ChainNode; match: (i: DeltaItem) => boolean; onOpenCall?: (id: number) => void
}) {
  const { current, items } = node
  // 搜索无命中 → 上文节点整组隐藏（本调用节点保留，页面不致空）
  if (!current && items.length > 0 && !items.some(match)) return null
  return (
    <section style={{
      marginBottom: 10, borderRadius: 10, overflow: 'hidden',
      border: current ? '1.5px solid rgba(22,119,255,.4)' : '1px dashed rgba(0,0,0,.15)',
      background: current ? 'rgba(22,119,255,.025)' : 'rgba(0,0,0,.015)',
    }}>
      <div style={{
        display: 'flex', alignItems: 'center', gap: 8, padding: '6px 12px', flexWrap: 'wrap',
        background: current
          ? 'linear-gradient(90deg, rgba(22,119,255,.08), transparent 60%)'
          : 'linear-gradient(90deg, rgba(0,0,0,.03), transparent 60%)',
        borderBottom: '1px solid rgba(0,0,0,.05)',
      }}>
        {current
          ? <RobotOutlined style={{ color: '#1677ff' }} />
          : <ClockCircleOutlined style={{ color: '#8c8c8c' }} />}
        <span style={{ fontSize: 12, color: current ? '#1677ff' : '#595959', fontWeight: current ? 600 : 400 }}>
          {node.label} <span className="mono">#{node.rowId}</span>
          {node.model && <> · {node.model}</>}
          {node.tsMs !== undefined && <> · {fmtTime(node.tsMs)}</>}
          {' '}· {node.itemCount} 项
        </span>
        {node.via === 'chain_m1' && (
          <Tooltip title="K=1 去尾挂载：父节点末项（被改写前的工具结果）已隐藏；点「详情」可见全量">
            <Tag color="volcano" style={{ marginInlineEnd: 0 }}>K=1 · 尾项已隐藏</Tag>
          </Tooltip>
        )}
        {node.via === 'prefix' && (
          <Tooltip title="前缀挂载（68 号）：本调用与父节点在更早的前缀处分叉，父节点尾部（重排/改写的部分）已隐藏；点「详情」可见全量">
            <Tag color="orange" style={{ marginInlineEnd: 0 }}>前缀挂载 · 尾部已隐藏</Tag>
          </Tooltip>
        )}
        {node.usage && usageBadge(node.usage)}
        <span style={{ flex: 1 }} />
        {!current && onOpenCall && (
          <Button type="link" size="small" icon={<ExportOutlined />}
                  onClick={e => { e.stopPropagation(); onOpenCall(node.rowId) }}>
            详情
          </Button>
        )}
      </div>
      <div style={{ padding: '6px 12px 10px' }}>
        <QaBody items={items} match={match} />
      </div>
    </section>
  )
}

// ――― 主组件 ―――

export function CallContentView({ detail, content, onOpenCall }: {
  detail: CallDetail
  content: CallContent | null
  onOpenCall: (id: number) => void
}) {
  const [needle, setNeedle] = useState('')
  const [typeFilter, setTypeFilter] = useState<string[]>([])
  // 65 号回溯状态
  const [groups, setGroups] = useState<ContextGroup[]>([])
  const [nextPrev, setNextPrev] = useState<PrevPointer | null>(null)
  const [walking, setWalking] = useState(false)
  const [walkError, setWalkError] = useState('')

  // content 换行（打开另一条调用）时重置回溯。
  // 初值 -2 ≠ 任何真实 id：抽屉每次打开都重挂载组件，首渲染也必须
  // 从 content.prev 初始化 nextPrev（否则永远显示"链首调用"——修 66 号讨论中发现）
  const contentId = content?.id ?? -1
  const [lastId, setLastId] = useState(-2)
  if (lastId !== contentId) {
    setLastId(contentId)
    setGroups([])
    setNextPrev(content?.prev ?? null)
    setWalkError('')
  }

  const items = content?.items ?? []
  // 连点竞态守卫：ref 同步生效（state 的 walking 要等重渲染，快连点会穿透）
  const walkingRef = useRef(false)

  const loadPrev = async () => {
    const target = nextPrev
    if (!target || walkingRef.current) return
    walkingRef.current = true
    setWalking(true)
    setWalkError('')
    try {
      const prevContent = await fetchCallContent(target.row_id)
      // 统一截断：item_count 为截断后展示数（K=0=全量 / K=1=去尾1 / prefix=截到命中处）
      //——delta 侧取前 N 项。118 号：只有精确挂在父行的 chain_id 上，父行的回答才在这个
      // 分支的历史里。去尾或前缀挂载时父行的请求被截掉了一段，它的回答是给被截掉那段的；
      // 子行回显了什么就显示什么，父行的回答不再照留
      const delta = prevContent.items.filter(i => i.source === 'delta').slice(0, target.item_count)
      const resp = target.via === 'chain_id'
        ? prevContent.items.filter(i => i.source === 'response')
        : []
      const items = [...delta, ...resp]
      // 去重：竞态下同一节点不重复压入
      setGroups(gs => gs.some(g => g.row.row_id === target.row_id)
        ? gs
        : [{ row: target, items }, ...gs])
      setNextPrev(prevContent.prev)
    } catch {
      setWalkError('上文读取失败，请重试。')
    } finally {
      walkingRef.current = false
      setWalking(false)
    }
  }

  const groups2 = useMemo(() => groupItems(items), [items])
  const n = needle.trim().toLowerCase()
  // 类型过滤（多选组合，空 = 全部）+ 关键词，可叠加——
  // 所有区块（含回溯组）共用此谓词
  const match = (i: DeltaItem) =>
    (typeFilter.length === 0 || typeFilter.includes(i.type))
    && (!n || i.content.toLowerCase().includes(n))
  const matchedTotal =
    groups.reduce((s, g) => s + g.items.filter(match).length, 0)
    + groups2.prevTurn.filter(match).length
    + (groups2.user && match(groups2.user) ? 1 : 0)
    + groups2.current.filter(match).length

  const typeCount = items.reduce((acc, item) => {
    acc[item.type] = (acc[item.type] ?? 0) + 1
    return acc
  }, {} as Record<string, number>)

  if (items.length === 0) {
    return <Empty description="本调用无 delta 内容（可能是首轮完整请求或异常路径）"
                 image={Empty.PRESENTED_IMAGE_SIMPLE} />
  }

  return (
    <div>
      {/* 工具栏 */}
      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginBottom: 12, flexWrap: 'wrap' }}>
        <Input prefix={<SearchOutlined />} allowClear
               placeholder="在本轮内容中搜索…（含已加载上文）"
               style={{ maxWidth: 260 }}
               value={needle} onChange={e => setNeedle(e.target.value)} />
        <Select mode="multiple" size="small" allowClear
                value={typeFilter} onChange={setTypeFilter}
                options={TYPE_FILTERS} style={{ minWidth: 150, maxWidth: 340 }}
                maxTagCount="responsive" placeholder="全部类型"
                popupMatchSelectWidth={false} />
        <span style={{ fontSize: 12, color: '#888' }}>
          本调用 {items.length} 项
          ({Object.entries(typeCount).map(([t, c]) => `${typeMeta(t).label}×${c}`).join(' ')})
        </span>
        {(typeFilter.length > 0 || n) && (
          <span style={{ fontSize: 12, color: '#1677ff' }}>匹配 {matchedTotal} 项</span>
        )}
      </div>

      {/* 65 号：上文回溯 */}
      {nextPrev ? (
        <Button block style={{ marginBottom: 10, borderStyle: 'dashed' }} loading={walking}
                icon={<UpOutlined />}
                onClick={() => void loadPrev()}>
          加载上一节点 · #{nextPrev.row_id}{nextPrev.model ? ` · ${nextPrev.model}` : ''} · {nextPrev.item_count} 项
        </Button>
      ) : groups.length > 0 ? (
        <p style={{ textAlign: 'center', color: '#999', fontSize: 12, marginBottom: 10 }}>
          已到链首（共回溯 {groups.length} 节点）
        </p>
      ) : (
        <p style={{ textAlign: 'center', color: '#bbb', fontSize: 12, marginBottom: 10 }}>
          <DownOutlined style={{ marginRight: 4 }} />链首调用 · 更早的对话不在此链上
        </p>
      )}
      {walkError && <p style={{ color: '#cf1322', fontSize: 12, marginBottom: 8 }}>{walkError}</p>}

      {/* 节点列表：上文（回溯）× N + 本调用——同一 ChainNodeView 组件 */}
      {groups.map(g => (
        <ChainNodeView key={g.row.row_id} match={match} onOpenCall={onOpenCall}
          node={{
            label: '上文', rowId: g.row.row_id, model: g.row.model, tsMs: g.row.ts_ms,
            itemCount: g.items.length, via: g.row.via, items: g.items,
            usage: {
              input_tokens: g.row.input_tokens, output_tokens: g.row.output_tokens,
              cache_read: g.row.cache_read,
            },
          }} />
      ))}
      <ChainNodeView match={match}
        node={{
          label: '本调用', rowId: detail.id, model: detail.model, tsMs: detail.ts_ms,
          itemCount: items.length, current: true, items,
        }} />
      {matchedTotal === 0 && <p style={{ color: '#888' }}>无匹配。</p>}
    </div>
  )
}
