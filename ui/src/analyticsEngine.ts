import type { SessionAnnotation, SessionAnnotationsStore, SliceAnatomy, TopologyNode } from './types'
import { durationLabel, fmtTokens, processLabel } from './display'

/** 单节点归一化输入口径（与后端 query.rs::cache_hit_range / #stats 100% 对齐） */
export function nodeTokenAccounting(n: TopologyNode): {
  totalInput: number
  uncachedInput: number
  cacheRead: number
  cacheWrite: number
  hitRate: number | null
} {
  const cacheRead = Math.max(0, n.cache_read || 0)
  const cacheWrite = Math.max(0, n.cache_write || 0)
  const rawInput = Math.max(0, n.input_tokens || 0)
  const totalInput = n.cache_read_in_input
    ? Math.max(rawInput, cacheRead)
    : rawInput + cacheRead + cacheWrite
  const uncachedInput = n.cache_read_in_input
    ? Math.max(0, totalInput - cacheRead)
    : rawInput + cacheWrite
  const hitRate = totalInput > 0 ? Math.min(1, cacheRead / totalInput) : null
  return { totalInput, uncachedInput, cacheRead, cacheWrite, hitRate }
}

export function isToolStopReason(reason: string | null | undefined): boolean {
  if (!reason) return false
  const r = reason.toLowerCase()
  return r === 'tool_use' || r === 'tool_calls' || r === 'function_call'
}

export function isSmallSidecarModel(model: string): boolean {
  const m = (model || '').toLowerCase()
  return (
    m.includes('haiku') ||
    m.includes('flash-lite') ||
    m.includes('nano') ||
    m.includes('-mini') ||
    m.endsWith('mini')
  )
}

export function humanSpanLabel(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return '0 ms'
  if (ms < 1000) return `${Math.round(ms)} ms`
  const totalSec = ms / 1000
  if (totalSec < 60) return `${totalSec.toFixed(1)} s`
  const totalMin = Math.floor(totalSec / 60)
  const remSec = Math.round(totalSec % 60)
  if (totalMin < 60) return remSec > 0 ? `${totalMin}m ${remSec}s` : `${totalMin}m`
  const hours = Math.floor(totalMin / 60)
  const remMin = totalMin % 60
  return remMin > 0 ? `${hours}h ${remMin}m` : `${hours}h`
}

export type ZeroCacheReason =
  | 'cold_start'
  | 'compact_rebuild'
  | 'ttl_expired'
  | 'model_switched'
  | 'prefix_or_miss'

export interface EnrichedTurn {
  node: TopologyNode
  /** 在主线水位图中的序号（从 1 开始；branch/sidecar 为 0） */
  turnIndex: number
  epoch: number
  role: 'main' | 'branch' | 'sidecar'
  /** 旁支细分类型：1 轮无工具旁问/进度词 ('btw') vs 报错重试/短分叉 ('retry') */
  branchKind?: 'btw' | 'retry' | null
  /** 旁支从主干哪一轮 #ID 分叉而出 */
  forkFromCallId?: number | null
  /** 该主干轮次直接派生的 ↳ Subagent 子会话 ID 列表 */
  spawnedChildIds?: string[]
  totalInput: number
  uncachedInput: number
  hitRate: number | null
  /** 距上一条主线轮次结束的空闲毫秒数 */
  gapFromPrevMs: number | null
  /** 所属用户提问序号（Q1, Q2...）及该问摘要 */
  questionIndex: number
  questionPreview: string | null
  /** 该父节点派生出多个子分支（Retry / /btw 分叉） */
  forkCount: number
  /** 是否为 Compacting / 上下文裁剪后的首轮 */
  isCompactAfter: boolean
  /** 是否为非压缩型缓存命中率骤降点（降幅 ≥35% 且水位 ≥10K） */
  isCacheCliff: boolean
  /** 缓存命中是否归零（<5% 且输入 ≥2K）或骤降——直接回答"哪一轮/哪个问题让缓存从 0 开始" */
  isZeroOrCliff: boolean
  zeroReason: ZeroCacheReason | null
  prevHitRate: number | null
}

export interface CompactEvent {
  index: number
  fromEpoch: number
  toEpoch: number
  beforeCallId: number
  afterCallId: number
  summaryCallId: number | null
  kind: 'summary_compact' | 'sliding_prune'
  beforeTokens: number
  afterTokens: number
  savedPerTurn: number
  compressionRatio: number
  releasedPct: number
  summaryInputTokens: number
  summaryOutputTokens: number
  cacheRebuildTokens: number
  /** 等效基础输入成本（按 1x 未缓存 + 1.25x cache_write + 0.1x cache_read + 4x output 折算） */
  compactEquivCost: number
  perTurnEquivSaving: number
  breakEvenTurns: number
  subsequentTurns: number
  grossCacheSaved: number
  netEquivSaved: number
  paidBack: boolean
}

export interface SessionPhasePill {
  key: string
  kind: 'all' | 'epoch' | 'user_turn'
  label: string
  startIndex: number // 0-based index into mainTurns
  endIndex: number   // inclusive 0-based index into mainTurns
  fromCallId: number
  toCallId: number
  turnCount: number
  questionPreview?: string | null
  startedZeroCache?: boolean
}

export interface AnalyzedSession {
  id: string
  sessionRef: string | null
  processName: string | null
  pid: number | null
  primaryModel: string
  startTsMs: number
  endTsMs: number
  minCallId: number
  maxCallId: number
  /** 会话的首条真实用户提问（去噪后） */
  firstPrompt: string | null
  /** 会话的最后一条真实用户提问（去噪后） */
  lastPrompt: string | null
  /** 是否为宿主框架自动触发的命令安全分类等后台短检查子会话 */
  isAutomatedHelper: boolean
  /** 会话内全部提问拼接小写索引（供顶部搜索框秒级检索） */
  allPromptsSearchText: string
  allNodes: TopologyNode[]
  mainTurns: EnrichedTurn[]
  /** 150 号 Step 2：从主干回溯剥离出的 ⑂ /btw 旁白插问与 Retry 废弃短枝 */
  branchTurns: EnrichedTurn[]
  sidecarTurns: EnrichedTurn[]
  /** 150 号 Step 3：挂载在当前主会话下的 ↳ Subagent 多轮子会话树（已按时间展平） */
  childSessions: AnalyzedSession[]
  parentSessionId: string | null
  parentCallId: number | null
  causalKind: string | null
  treeTotalCalls: number
  treeTotalInputTokens: number
  treeTotalOutputTokens: number
  treeTotalCacheRead: number
  compacts: CompactEvent[]
  phases: SessionPhasePill[]
  forkPoints: number
  cacheCliffs: number[]
  peakContextTokens: number
  totalInputTokens: number
  totalOutputTokens: number
  totalCacheRead: number
  weightedHitRate: number | null
  exactTopology: boolean
}

/** 紧凑可读的会话活跃时间标签（当天显示 "今天 HH:mm"，跨天显示 "MM-DD HH:mm"） */
export function sessionTimeLabel(tsMs: number, zh = true): string {
  const d = new Date(tsMs)
  const now = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const hhmm = `${pad(d.getHours())}:${pad(d.getMinutes())}`
  if (
    d.getFullYear() === now.getFullYear() &&
    d.getMonth() === now.getMonth() &&
    d.getDate() === now.getDate()
  ) {
    return zh ? `今天 ${hhmm}` : `Today ${hhmm}`
  }
  if (d.getFullYear() === now.getFullYear()) {
    return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${hhmm}`
  }
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${hhmm}`
}

/** 稳定匹配某会话的置顶/标签注解（支持根 ID、session_ref、或任意锚点 call_id 跨窗口匹配） */
export function resolveSessionAnnotation(
  session: AnalyzedSession,
  store: SessionAnnotationsStore,
): { key: string; ann: SessionAnnotation | null } {
  const map = store.sessions ?? {}
  if (map[session.id]) return { key: session.id, ann: map[session.id] }
  if (session.sessionRef) {
    for (const [k, v] of Object.entries(map)) {
      if (v.session_ref && v.session_ref === session.sessionRef) {
        return { key: k, ann: v }
      }
    }
  }
  const idSet = new Set(session.allNodes.map((n) => n.id))
  for (const [k, v] of Object.entries(map)) {
    if (v.anchor_ids && v.anchor_ids.some((aid) => idSet.has(aid))) {
      return { key: k, ann: v }
    }
  }
  return { key: session.id, ann: null }
}

export interface SliceModelShare {
  model: string
  calls: number
  totalInput: number
  outputTokens: number
  cacheRead: number
  hitRate: number | null
}

export interface SliceMetrics {
  label: string
  fromCallId: number
  toCallId: number
  totalCalls: number
  mainCalls: number
  sidecarCalls: number
  completedCalls: number
  abortedCalls: number
  pendingCalls: number
  toolCallTurns: number
  finalAnswerTurns: number
  parserErrorCalls: number
  // Token & Cache
  totalInput: number
  totalOutput: number
  cacheRead: number
  cacheWrite: number
  uncachedInput: number
  weightedHitRate: number | null
  avgTurnHitRate: number | null
  // Active Work, Tool Execution & User Idle Span
  wallClockMs: number
  apiCumulativeMs: number
  activeApiSpanMs: number
  toolExecMs: number
  userIdleMs: number
  activeWorkMs: number
  localToolGapMs: number
  avgDurationMs: number
  p50DurationMs: number
  p95DurationMs: number
  maxDurationMs: number
  // L3 Streaming & Network Health
  l3TtftCount: number
  avgTtftMs: number | null
  p50TtftMs: number | null
  p95TtftMs: number | null
  thinkingCount: number
  avgThinkingMs: number | null
  tpsCount: number
  avgOutputTps: number | null
  connCoveredCount: number
  connReusedCount: number
  connReuseRate: number | null
  avgNewConnectMs: number | null
  abortClientCount: number
  abortUpstreamCount: number
  abortTimeoutCount: number
  wireReqBytes: number
  wireRespBytes: number
  wireCoveredCount: number
  byModel: SliceModelShare[]
}

function percentile(sortedAsc: number[], p: number): number {
  if (sortedAsc.length === 0) return 0
  const idx = Math.min(sortedAsc.length - 1, Math.max(0, Math.floor((sortedAsc.length - 1) * p)))
  return sortedAsc[idx]
}

const IDLE_SPLIT_MS = 30 * 60 * 1000

/**
 * 150 号极简无进程三步会话归类引擎（全程零 `pid` / `process_name` 耦合）：
 * - Step 1（成链）：`prev_row_id`（含 `session_ref` 冲突否决与 `first_ur_id` 续链）∪ 相同 `session_ref`；
 * - Step 2（分主旁）：在每条链内从末轮沿父指针一路回溯唯一主干（Trunk），偏离主干的短叶子剥离为 `⑂ /btw` 或 `Retry`；
 * - Step 3（接因果）：消费后端 24 字符唯一输出锚点因果边（`causal_parent_id` / `causal_kind`）：
 *     - `"compact"` → 跨断链拼接为 `Epoch 1 → Epoch 2`；
 *     - `"spawn" | "return"` 且 1 轮无工具（或命令安全分类短链）→ 吸收入父会话 `sidecarTurns`；
 *     - `"spawn" | "return"` 且多轮/含工具 → 挂载为父会话的 `↳ childSessions` 子会话树。
 */
export function buildAnalyzedSessions(
  rawNodes: TopologyNode[],
  fallbackHeuristic = false,
): AnalyzedSession[] {
  if (rawNodes.length === 0) return []
  const asc = [...rawNodes].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id)
  const byId = new Map<number, TopologyNode>()
  for (const n of asc) byId.set(n.id, n)

  const parentUf = new Map<number, number>()
  for (const n of asc) parentUf.set(n.id, n.id)
  const find = (x: number): number => {
    let r = x
    while (parentUf.get(r) !== r) r = parentUf.get(r)!
    let c = x
    while (c !== r) {
      const nxt = parentUf.get(c)!
      parentUf.set(c, r)
      c = nxt
    }
    return r
  }
  const union = (a: number, b: number) => {
    const ra = find(a)
    const rb = find(b)
    if (ra !== rb) {
      if (ra < rb) parentUf.set(rb, ra)
      else parentUf.set(ra, rb)
    }
  }

  const anyExactLink =
    !fallbackHeuristic &&
    asc.some((n) => n.prev_row_id !== null || Boolean(n.session_ref) || Boolean(n.causal_parent_id))

  // 记录节点在链内的有效直接父节点（供 Step 2 主干回溯）
  const effectiveParent = new Map<number, number | null>()

  if (!fallbackHeuristic) {
    // Step 1：纯内容前缀链 + 显式 session_ref（零 PID / 进程名参与！）
    const bySessionRef = new Map<string, number>()
    for (const n of asc) {
      const sr = n.session_ref?.trim() || ''
      let linkedParent: number | null = null
      if (n.prev_row_id !== null && byId.has(n.prev_row_id)) {
        const pNode = byId.get(n.prev_row_id)!
        const psr = pNode.session_ref?.trim() || ''
        // 冲突 session_ref 一票否决假挂载
        if (!(sr && psr && sr !== psr)) {
          union(n.id, n.prev_row_id)
          linkedParent = n.prev_row_id
        }
      }
      if (sr) {
        const prev = bySessionRef.get(sr)
        if (prev !== undefined) {
          union(n.id, prev)
          if (linkedParent === null) linkedParent = prev
        }
        bySessionRef.set(sr, n.id)
      }
      effectiveParent.set(n.id, linkedParent)
    }
  } else {
    // 仅当后端未提供 L2 接口时的兼容回退
    const lastByProc = new Map<string, TopologyNode>()
    for (const n of asc) {
      const key = `${n.process_name ?? ''}::${n.pid ?? 'none'}`
      const prev = lastByProc.get(key)
      if (prev && n.ts_ms - (prev.ts_ms + prev.duration_ms) <= IDLE_SPLIT_MS) {
        union(prev.id, n.id)
        effectiveParent.set(n.id, prev.id)
      } else {
        effectiveParent.set(n.id, null)
      }
      lastByProc.set(key, n)
    }
  }

  interface BranchItem {
    node: TopologyNode
    kind: 'btw' | 'retry'
    forkFromCallId: number | null
  }

  interface BaseChain {
    rootId: number
    nodes: TopologyNode[]
    trunkNodes: TopologyNode[]
    branchItems: BranchItem[]
    forkChildrenCount: Map<number, number>
    startTs: number
    endTs: number
    hasToolUse: boolean
    causalParentCallId: number | null
    causalKind: string | null
  }

  const groups = new Map<number, TopologyNode[]>()
  for (const n of asc) {
    const r = find(n.id)
    const arr = groups.get(r) ?? []
    arr.push(n)
    groups.set(r, arr)
  }

  const chainByRoot = new Map<number, BaseChain>()
  const chainRootByCallId = new Map<number, number>()

  // Step 2：在每条基础链内从最终主叶子沿 effectiveParent 回溯主干（Trunk），剥离 ⑂ /btw 与 Retry 旁支
  for (const [rootId, list] of groups) {
    list.sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id)
    const localIds = new Set(list.map((x) => x.id))
    for (const x of list) chainRootByCallId.set(x.id, rootId)

    const parInChain = new Map<number, number | null>()
    const childrenInChain = new Map<number, number[]>()
    for (const x of list) {
      const p = effectiveParent.get(x.id) ?? null
      const validP = p !== null && localIds.has(p) ? p : null
      parInChain.set(x.id, validP)
      if (validP !== null) {
        const ch = childrenInChain.get(validP) ?? []
        ch.push(x.id)
        childrenInChain.set(validP, ch)
      }
    }

    const depth = new Map<number, number>()
    for (const x of list) {
      const p = parInChain.get(x.id) ?? null
      depth.set(x.id, p !== null ? (depth.get(p) ?? 0) + 1 : 1)
    }

    const pickBestLeaf = (candidates: TopologyNode[]): TopologyNode => {
      let best = candidates[candidates.length - 1]
      let bestSc: [number, number, number, number] = [-1, -1, -1, -1]
      for (const x of candidates) {
        const ok = x.completeness === 'Complete' && !x.abort_source ? 1 : 0
        const sc: [number, number, number, number] = [ok, depth.get(x.id) ?? 1, x.ts_ms, x.id]
        if (
          sc[0] > bestSc[0] ||
          (sc[0] === bestSc[0] && sc[1] > bestSc[1]) ||
          (sc[0] === bestSc[0] && sc[1] === bestSc[1] && sc[2] > bestSc[2]) ||
          (sc[0] === bestSc[0] && sc[1] === bestSc[1] && sc[2] === bestSc[2] && sc[3] > bestSc[3])
        ) {
          bestSc = sc
          best = x
        }
      }
      return best
    }

    const trunkSet = new Set<number>()
    let cur: number | null = pickBestLeaf(list).id
    while (cur !== null && !trunkSet.has(cur)) {
      trunkSet.add(cur)
      cur = parInChain.get(cur) ?? null
    }

    // 保留链内前序多轮 Epoch 段（≥3 轮的连续历史世代，如多次 Compact 重挂回首轮锚点），仅剥离 ≤2 轮的短叶子旁支（/btw 或 Retry）
    while (true) {
      const remaining = list.filter((x) => !trunkSet.has(x.id))
      if (remaining.length < 3) break
      const remSubtrees = new Map<number, TopologyNode[]>()
      for (const x of remaining) {
        let c = x.id
        while (parInChain.get(c) !== null && !trunkSet.has(parInChain.get(c)!)) {
          c = parInChain.get(c)!
        }
        const arr = remSubtrees.get(c) ?? []
        arr.push(x)
        remSubtrees.set(c, arr)
      }
      let addedLongEpoch = false
      for (const [, subList] of remSubtrees) {
        if (subList.length >= 3) {
          let leafCur: number | null = pickBestLeaf(subList).id
          while (leafCur !== null && !trunkSet.has(leafCur)) {
            trunkSet.add(leafCur)
            leafCur = parInChain.get(leafCur) ?? null
          }
          addedLongEpoch = true
        }
      }
      if (!addedLongEpoch) break
    }

    const trunkNodes = list.filter((x) => trunkSet.has(x.id))
    const offNodes = list.filter((x) => !trunkSet.has(x.id))

    const subtrees = new Map<number, TopologyNode[]>()
    for (const x of offNodes) {
      let c = x.id
      while (parInChain.get(c) !== null && !trunkSet.has(parInChain.get(c)!)) {
        c = parInChain.get(c)!
      }
      const arr = subtrees.get(c) ?? []
      arr.push(x)
      subtrees.set(c, arr)
    }

    const branchItems: BranchItem[] = []
    const offForkCount = new Map<number, number>()
    for (const [subRootId, subList] of subtrees) {
      const forkAt = parInChain.get(subRootId) ?? null
      if (forkAt !== null) {
        offForkCount.set(forkAt, (offForkCount.get(forkAt) ?? 1) + 1)
      }
      const head = byId.get(subRootId)!
      const subHasTool = subList.some(
        (y) => isToolStopReason(y.stop_reason) || Boolean(y.tool_preview) || y.delta_counts.tc > 0,
      )
      const isAbortedOrEmpty =
        head.completeness !== 'Complete' || Boolean(head.abort_source) || (head.output_tokens || 0) === 0
      const trunkSibs = (forkAt !== null ? childrenInChain.get(forkAt) ?? [] : []).filter((id) =>
        trunkSet.has(id),
      )
      const samePromptRetry =
        Boolean(head.user_preview) &&
        trunkSibs.some((sid) => (byId.get(sid)?.user_preview ?? '') === (head.user_preview ?? ''))
      const bKind: 'btw' | 'retry' =
        subList.length === 1 && !subHasTool && !isAbortedOrEmpty && !samePromptRetry ? 'btw' : 'retry'
      for (const node of subList) {
        branchItems.push({ node, kind: bKind, forkFromCallId: forkAt })
      }
    }

    const forkChildrenCount = offForkCount

    const hasToolUse = list.some(
      (x) =>
        isToolStopReason(x.stop_reason) ||
        Boolean(x.tool_preview) ||
        x.delta_counts.tc > 0 ||
        x.delta_counts.tr > 0,
    )
    const first = list[0]
    chainByRoot.set(rootId, {
      rootId,
      nodes: list,
      trunkNodes,
      branchItems,
      forkChildrenCount,
      startTs: first.ts_ms,
      endTs: Math.max(...list.map((x) => x.ts_ms + Math.max(0, x.duration_ms))),
      hasToolUse,
      causalParentCallId: first.causal_parent_id ?? null,
      causalKind: first.causal_kind ?? null,
    })
  }

  // Step 3A：按确定性 causal_kind === 'compact' 拼接跨断链世代（Epoch 1 → Epoch 2）
  const compactPrev = new Map<number, number>() // nextRoot -> prevRoot
  const compactNext = new Map<number, number>() // prevRoot -> nextRoot
  const sortedChains = [...chainByRoot.values()].sort((a, b) => a.startTs - b.startTs || a.rootId - b.rootId)

  for (const ch of sortedChains) {
    if (ch.causalKind === 'compact' && ch.causalParentCallId !== null) {
      const targetRoot = chainRootByCallId.get(ch.causalParentCallId)
      if (
        targetRoot !== undefined &&
        targetRoot !== ch.rootId &&
        !compactNext.has(targetRoot) &&
        !compactPrev.has(ch.rootId)
      ) {
        // 防环
        let cur: number | undefined = targetRoot
        let cycle = false
        while (cur !== undefined) {
          if (cur === ch.rootId) {
            cycle = true
            break
          }
          cur = compactPrev.get(cur)
        }
        if (!cycle) {
          compactPrev.set(ch.rootId, targetRoot)
          compactNext.set(targetRoot, ch.rootId)
        }
      }
    }
  }

  // 找到每条链经过 Compact 缝合后的逻辑轨迹头 headRoot
  const threadHeadOfChain = new Map<number, number>()
  for (const ch of sortedChains) {
    let head = ch.rootId
    while (compactPrev.has(head)) head = compactPrev.get(head)!
    threadHeadOfChain.set(ch.rootId, head)
  }

  // Step 3B：按 causal_kind === 'spawn' | 'return' 区分 ⚙️ Sidecar 与 ↳ Subagent 子会话
  const sidecarsByThreadHead = new Map<number, TopologyNode[]>()
  const consumedSidecarHeads = new Set<number>()
  const subagentParentLink = new Map<number, { parentHead: number; parentCallId: number; kind: string }>()

  for (const ch of sortedChains) {
    if (compactPrev.has(ch.rootId)) continue // 非轨迹首段已并入对应 Thread
    if (
      (ch.causalKind === 'spawn' || ch.causalKind === 'return') &&
      ch.causalParentCallId !== null &&
      !compactNext.has(ch.rootId)
    ) {
      const rawParentChain = chainRootByCallId.get(ch.causalParentCallId)
      if (rawParentChain === undefined) continue
      const parentHead = threadHeadOfChain.get(rawParentChain) ?? rawParentChain
      if (parentHead === ch.rootId) continue

      const firstPrompt = ch.nodes.find((x) => Boolean(x.user_preview))?.user_preview ?? ''
      const isSingleNoTool = ch.nodes.length === 1 && !ch.hasToolUse
      const isClassifierHelper =
        firstPrompt.startsWith('Classify the following command') && ch.nodes.length <= 6

      if (isSingleNoTool || isClassifierHelper) {
        const arr = sidecarsByThreadHead.get(parentHead) ?? []
        arr.push(...ch.nodes)
        sidecarsByThreadHead.set(parentHead, arr)
        consumedSidecarHeads.add(ch.rootId)
      } else {
        subagentParentLink.set(ch.rootId, {
          parentHead,
          parentCallId: ch.causalParentCallId,
          kind: ch.causalKind,
        })
      }
    }
  }

  // 为每条存活的 Thread（主会话与各多轮 Subagent）构建独立的 AnalyzedSession
  const builtByHead = new Map<number, AnalyzedSession>()

  for (const headChain of sortedChains) {
    if (compactPrev.has(headChain.rootId) || consumedSidecarHeads.has(headChain.rootId)) continue

    const epochChains: BaseChain[] = []
    let curId: number | undefined = headChain.rootId
    while (curId !== undefined) {
      const seg = chainByRoot.get(curId)
      if (!seg) break
      epochChains.push(seg)
      curId = compactNext.get(curId)
    }

    const sidecarNodes: TopologyNode[] = [...(sidecarsByThreadHead.get(headChain.rootId) ?? [])]
    const allBranchItems: { item: BranchItem; epoch: number }[] = []
    const mainNodesWithEpoch: { node: TopologyNode; trackEpoch: number }[] = []
    const mergedForkCounts = new Map<number, number>()

    epochChains.forEach((seg, idx) => {
      const ep = idx + 1
      for (const [k, cnt] of seg.forkChildrenCount) mergedForkCounts.set(k, cnt)
      for (const bi of seg.branchItems) allBranchItems.push({ item: bi, epoch: ep })
      for (const n of seg.trunkNodes) {
        mainNodesWithEpoch.push({ node: n, trackEpoch: ep })
      }
    })

    // 扫描主干序列：识别跨 Epoch / 同 session_ref 内的 Compacting 经济账 + 缓存归零/骤降点
    const mainTurns: EnrichedTurn[] = []
    const compacts: CompactEvent[] = []
    const cacheCliffs: number[] = []
    let currentEpoch = 1
    let prevTrackEpoch = mainNodesWithEpoch[0]?.trackEpoch ?? 1
    let curQuestionIdx = 0
    let curQuestionPreview: string | null = null

    const pendingCompacts: {
      turnArrayIdx: number
      fromEpoch: number
      toEpoch: number
      beforeTurn: EnrichedTurn
      afterNode: TopologyNode
      afterAcct: ReturnType<typeof nodeTokenAccounting>
      summaryNode: TopologyNode | null
    }[] = []

    for (let i = 0; i < mainNodesWithEpoch.length; i++) {
      const { node, trackEpoch } = mainNodesWithEpoch[i]
      const acct = nodeTokenAccounting(node)
      const prevMain = mainTurns.length > 0 ? mainTurns[mainTurns.length - 1] : null

      let isCompactAfter = false
      let detectedSummary: TopologyNode | null = null

      if (prevMain) {
        const crossedStitchedTrack = trackEpoch !== prevTrackEpoch
        // 同一已证实链内发生上下文压缩重置（断链或重挂回早期锚点，且水位悬崖下降）
        const intraChainCompact =
          !crossedStitchedTrack &&
          (!node.has_prev_id || node.prev_row_id !== prevMain.node.id) &&
          prevMain.totalInput >= 30_000 &&
          acct.totalInput < prevMain.totalInput * 0.65 &&
          prevMain.totalInput - acct.totalInput >= 15_000

        if (crossedStitchedTrack || intraChainCompact) {
          if (
            mainTurns.length >= 2 &&
            !isToolStopReason(prevMain.node.stop_reason) &&
            prevMain.node.output_tokens >= 250 &&
            prevMain.totalInput >= mainTurns[mainTurns.length - 2].totalInput * 0.85
          ) {
            detectedSummary = prevMain.node
          }
          isCompactAfter = true
          const fromEp = currentEpoch
          currentEpoch += 1
          pendingCompacts.push({
            turnArrayIdx: mainTurns.length,
            fromEpoch: fromEp,
            toEpoch: currentEpoch,
            beforeTurn: prevMain,
            afterNode: node,
            afterAcct: acct,
            summaryNode: detectedSummary,
          })
        }
      }
      prevTrackEpoch = trackEpoch

      const prevHit = prevMain ? prevMain.hitRate : null
      const gapFromPrevMs = prevMain
        ? Math.max(0, node.ts_ms - (prevMain.node.ts_ms + Math.max(0, prevMain.node.duration_ms)))
        : null

      if (i === 0 || node.has_user_turn || Boolean(node.user_preview)) {
        curQuestionIdx += 1
        if (node.user_preview) {
          curQuestionPreview = node.user_preview
        } else if (i === 0) {
          curQuestionPreview = null
        }
      }

      const isCacheCliff =
        !isCompactAfter &&
        prevMain !== null &&
        acct.totalInput >= 10_000 &&
        prevHit !== null &&
        acct.hitRate !== null &&
        prevHit - acct.hitRate >= 0.35

      const isZeroStart =
        acct.totalInput >= 2_000 &&
        (acct.cacheRead === 0 || (acct.hitRate !== null && acct.hitRate < 0.05))
      const isZeroOrCliff = isCacheCliff || isZeroStart

      let zeroReason: ZeroCacheReason | null = null
      if (isZeroOrCliff) {
        if (!prevMain) zeroReason = 'cold_start'
        else if (isCompactAfter) zeroReason = 'compact_rebuild'
        else if (prevMain.node.model && node.model && prevMain.node.model !== node.model) {
          zeroReason = 'model_switched'
        } else if (gapFromPrevMs !== null && gapFromPrevMs >= 5 * 60 * 1000) {
          zeroReason = 'ttl_expired'
        } else {
          zeroReason = 'prefix_or_miss'
        }
      }

      if (isCacheCliff) cacheCliffs.push(node.id)

      mainTurns.push({
        node,
        turnIndex: i + 1,
        epoch: currentEpoch,
        role: 'main',
        spawnedChildIds: [],
        totalInput: acct.totalInput,
        uncachedInput: acct.uncachedInput,
        hitRate: acct.hitRate,
        gapFromPrevMs,
        questionIndex: curQuestionIdx,
        questionPreview: curQuestionPreview,
        forkCount: mergedForkCounts.get(node.id) ?? 0,
        isCompactAfter,
        isCacheCliff,
        isZeroOrCliff,
        zeroReason,
        prevHitRate: prevHit,
      })
    }

    for (let cIdx = 0; cIdx < pendingCompacts.length; cIdx++) {
      const pc = pendingCompacts[cIdx]
      const nextCompactIdx =
        cIdx + 1 < pendingCompacts.length ? pendingCompacts[cIdx + 1].turnArrayIdx : mainTurns.length
      const subsequentTurns = Math.max(0, nextCompactIdx - pc.turnArrayIdx)
      const beforeTokens = pc.beforeTurn.totalInput
      const afterTokens = pc.afterAcct.totalInput
      const savedPerTurn = Math.max(0, beforeTokens - afterTokens)
      const compressionRatio = beforeTokens / Math.max(1, afterTokens)
      const releasedPct = beforeTokens > 0 ? (savedPerTurn / beforeTokens) * 100 : 0

      let summaryIn = 0
      let summaryOut = 0
      let summaryEquiv = 0
      if (pc.summaryNode) {
        const sAcct = nodeTokenAccounting(pc.summaryNode)
        summaryIn = sAcct.totalInput
        summaryOut = pc.summaryNode.output_tokens
        summaryEquiv =
          sAcct.uncachedInput * 1.0 +
          sAcct.cacheWrite * 0.25 +
          sAcct.cacheRead * 0.1 +
          summaryOut * 4.0
      }

      const cacheRebuildTokens = pc.afterAcct.uncachedInput
      const rebuildExtraEquiv =
        Math.max(0, pc.afterAcct.uncachedInput - pc.afterAcct.cacheWrite) * 0.9 +
        pc.afterAcct.cacheWrite * 1.15
      const compactEquivCost = Math.round(summaryEquiv + rebuildExtraEquiv)
      const perTurnEquivSaving = Math.max(1, Math.round(savedPerTurn * 0.1))
      const breakEvenTurns = Math.max(1, Math.ceil(compactEquivCost / perTurnEquivSaving))
      const grossCacheSaved = savedPerTurn * subsequentTurns
      const netEquivSaved = Math.round(subsequentTurns * perTurnEquivSaving - compactEquivCost)

      compacts.push({
        index: cIdx + 1,
        fromEpoch: pc.fromEpoch,
        toEpoch: pc.toEpoch,
        beforeCallId: pc.beforeTurn.node.id,
        afterCallId: pc.afterNode.id,
        summaryCallId: pc.summaryNode?.id ?? null,
        kind: pc.summaryNode ? 'summary_compact' : 'sliding_prune',
        beforeTokens,
        afterTokens,
        savedPerTurn,
        compressionRatio,
        releasedPct,
        summaryInputTokens: summaryIn,
        summaryOutputTokens: summaryOut,
        cacheRebuildTokens,
        compactEquivCost,
        perTurnEquivSaving,
        breakEvenTurns,
        subsequentTurns,
        grossCacheSaved,
        netEquivSaved,
        paidBack: subsequentTurns >= breakEvenTurns,
      })
    }

    const branchTurns: EnrichedTurn[] = allBranchItems
      .sort((a, b) => a.item.node.ts_ms - b.item.node.ts_ms || a.item.node.id - b.item.node.id)
      .map(({ item, epoch }) => {
        const acct = nodeTokenAccounting(item.node)
        return {
          node: item.node,
          turnIndex: 0,
          epoch,
          role: 'branch',
          branchKind: item.kind,
          forkFromCallId: item.forkFromCallId,
          totalInput: acct.totalInput,
          uncachedInput: acct.uncachedInput,
          hitRate: acct.hitRate,
          gapFromPrevMs: null,
          questionIndex: 0,
          questionPreview: item.node.user_preview ?? null,
          forkCount: 0,
          isCompactAfter: false,
          isCacheCliff: false,
          isZeroOrCliff: false,
          zeroReason: null,
          prevHitRate: null,
        }
      })

    const sidecarTurns: EnrichedTurn[] = sidecarNodes
      .sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id)
      .map((n) => {
        const acct = nodeTokenAccounting(n)
        return {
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
        }
      })

    const allSessionNodes = [
      ...mainTurns.map((t) => t.node),
      ...branchTurns.map((t) => t.node),
      ...sidecarTurns.map((t) => t.node),
    ].sort((a, b) => a.ts_ms - b.ts_ms || a.id - b.id)

    const phases: SessionPhasePill[] = []
    if (mainTurns.length > 0) {
      phases.push({
        key: 'all',
        kind: 'all',
        label: `1..${mainTurns.length}`,
        startIndex: 0,
        endIndex: mainTurns.length - 1,
        fromCallId: mainTurns[0].node.id,
        toCallId: mainTurns[mainTurns.length - 1].node.id,
        turnCount: mainTurns.length,
      })
      if (currentEpoch > 1) {
        for (let ep = 1; ep <= currentEpoch; ep++) {
          const sIdx = mainTurns.findIndex((t) => t.epoch === ep)
          let eIdx = -1
          for (let k = mainTurns.length - 1; k >= 0; k--) {
            if (mainTurns[k].epoch === ep) {
              eIdx = k
              break
            }
          }
          if (sIdx >= 0 && eIdx >= sIdx) {
            phases.push({
              key: `epoch-${ep}`,
              kind: 'epoch',
              label: `Epoch ${ep}`,
              startIndex: sIdx,
              endIndex: eIdx,
              fromCallId: mainTurns[sIdx].node.id,
              toCallId: mainTurns[eIdx].node.id,
              turnCount: eIdx - sIdx + 1,
            })
          }
        }
      }
      const userTurnStarts: number[] = []
      mainTurns.forEach((t, idx) => {
        if (idx === 0 || t.node.has_user_turn || Boolean(t.node.user_preview)) {
          userTurnStarts.push(idx)
        }
      })
      if (userTurnStarts.length > 1 && userTurnStarts.length <= 36) {
        userTurnStarts.forEach((sIdx, qIdx) => {
          const eIdx =
            qIdx + 1 < userTurnStarts.length ? userTurnStarts[qIdx + 1] - 1 : mainTurns.length - 1
          const headTurn = mainTurns[sIdx]
          const hasZeroInPhase = mainTurns
            .slice(sIdx, eIdx + 1)
            .some((x) => x.isZeroOrCliff)
          phases.push({
            key: `q-${qIdx + 1}`,
            kind: 'user_turn',
            label: `Q${qIdx + 1}`,
            startIndex: sIdx,
            endIndex: eIdx,
            fromCallId: headTurn.node.id,
            toCallId: mainTurns[eIdx].node.id,
            turnCount: eIdx - sIdx + 1,
            questionPreview: headTurn.node.user_preview ?? headTurn.questionPreview,
            startedZeroCache: headTurn.isZeroOrCliff || hasZeroInPhase,
          })
        })
      }
    }

    let totalIn = 0
    let totalOut = 0
    let totalCache = 0
    let peakCtx = 0
    const modelWeights = new Map<string, number>()
    for (const n of allSessionNodes) {
      const a = nodeTokenAccounting(n)
      totalIn += a.totalInput
      totalOut += Math.max(0, n.output_tokens || 0)
      totalCache += a.cacheRead
      if (a.totalInput > peakCtx) peakCtx = a.totalInput
      const m = n.model || ''
      modelWeights.set(m, (modelWeights.get(m) ?? 0) + Math.max(1, a.totalInput))
    }
    let primaryModel = allSessionNodes[0]?.model || ''
    let bestWeight = -1
    for (const [m, w] of modelWeights) {
      if (w > bestWeight) {
        bestWeight = w
        primaryModel = m
      }
    }

    const forkPoints = mainTurns.filter((t) => t.forkCount > 1).length
    const promptsInMain = mainTurns
      .map((t) => t.node.user_preview)
      .filter((p): p is string => Boolean(p && p.trim()))
    const promptsFallback =
      promptsInMain.length > 0
        ? promptsInMain
        : allSessionNodes
            .map((n) => n.user_preview)
            .filter((p): p is string => Boolean(p && p.trim()))
    const firstPrompt = promptsFallback.length > 0 ? promptsFallback[0] : null
    const lastPrompt =
      promptsFallback.length > 0 ? promptsFallback[promptsFallback.length - 1] : null
    const hasSubmitVerdict = allSessionNodes.some((n) =>
      Boolean(n.tool_preview?.includes('submit_verdict')),
    )
    const isAutomatedHelper =
      mainTurns.length <= 6 &&
      (Boolean(firstPrompt?.startsWith('Classify the following command')) || hasSubmitVerdict)
    const sessionRef =
      mainTurns.map((t) => t.node.session_ref).find((s): s is string => Boolean(s && s.trim())) ??
      null

    // 仅用于展示角标（取出现频次最高的非空进程名与最新 PID）
    const latestWithProc = [...allSessionNodes].reverse().find((n) => Boolean(n.process_name))
    const subLink = subagentParentLink.get(headChain.rootId)

    builtByHead.set(headChain.rootId, {
      id: `sess-${headChain.rootId}`,
      sessionRef,
      processName: latestWithProc?.process_name ?? allSessionNodes[0]?.process_name ?? null,
      pid: latestWithProc?.pid ?? allSessionNodes[0]?.pid ?? null,
      primaryModel,
      startTsMs: allSessionNodes[0].ts_ms,
      endTsMs: Math.max(...allSessionNodes.map((n) => n.ts_ms + Math.max(0, n.duration_ms))),
      minCallId: Math.min(...allSessionNodes.map((n) => n.id)),
      maxCallId: Math.max(...allSessionNodes.map((n) => n.id)),
      firstPrompt,
      lastPrompt,
      isAutomatedHelper,
      allPromptsSearchText: [
        ...promptsFallback,
        ...branchTurns.map((b) => b.node.user_preview ?? '').filter(Boolean),
      ]
        .join(' ')
        .toLowerCase(),
      allNodes: allSessionNodes,
      mainTurns,
      branchTurns,
      sidecarTurns,
      childSessions: [],
      parentSessionId: subLink ? `sess-${subLink.parentHead}` : null,
      parentCallId: subLink?.parentCallId ?? null,
      causalKind: subLink?.kind ?? null,
      treeTotalCalls: allSessionNodes.length,
      treeTotalInputTokens: totalIn,
      treeTotalOutputTokens: totalOut,
      treeTotalCacheRead: totalCache,
      compacts,
      phases,
      forkPoints,
      cacheCliffs,
      peakContextTokens: peakCtx,
      totalInputTokens: totalIn,
      totalOutputTokens: totalOut,
      totalCacheRead: totalCache,
      weightedHitRate: totalIn > 0 ? totalCache / totalIn : null,
      exactTopology: anyExactLink,
    })
  }

  // 将所有 ↳ Subagent 子会话（支持多级委托）向上归拢到顶层根会话的 childSessions，并在父轮打标
  const findUltimateRootHead = (head: number): number => {
    const visited = new Set<number>([head])
    let cur = head
    while (subagentParentLink.has(cur)) {
      const nxt = subagentParentLink.get(cur)!.parentHead
      if (visited.has(nxt) || !builtByHead.has(nxt)) break
      visited.add(nxt)
      cur = nxt
    }
    return cur
  }

  const rootSessions: AnalyzedSession[] = []
  for (const [headId, sess] of builtByHead) {
    const directLink = subagentParentLink.get(headId)
    if (directLink && builtByHead.has(directLink.parentHead)) {
      // 在直接父会话的对应主干轮次上记录派生子会话 ID
      const directParent = builtByHead.get(directLink.parentHead)!
      const triggerTurn = directParent.mainTurns.find((t) => t.node.id === directLink.parentCallId)
      if (triggerTurn) {
        triggerTurn.spawnedChildIds = [...(triggerTurn.spawnedChildIds ?? []), sess.id]
      }
      const rootHead = findUltimateRootHead(headId)
      if (rootHead !== headId && builtByHead.has(rootHead)) {
        builtByHead.get(rootHead)!.childSessions.push(sess)
        continue
      }
    }
    rootSessions.push(sess)
  }

  // 汇总每棵根任务树的 childSessions 排序、全文检索索引与整树 Token 总账
  for (const root of rootSessions) {
    if (root.childSessions.length > 0) {
      root.childSessions.sort((a, b) => a.startTsMs - b.startTsMs || a.minCallId - b.minCallId)
      let treeCalls = root.allNodes.length
      let treeIn = root.totalInputTokens
      let treeOut = root.totalOutputTokens
      let treeCache = root.totalCacheRead
      let maxEnd = root.endTsMs
      const extraSearch: string[] = [root.allPromptsSearchText]
      for (const ch of root.childSessions) {
        treeCalls += ch.allNodes.length
        treeIn += ch.totalInputTokens
        treeOut += ch.totalOutputTokens
        treeCache += ch.totalCacheRead
        if (ch.endTsMs > maxEnd) maxEnd = ch.endTsMs
        extraSearch.push(ch.allPromptsSearchText, ch.primaryModel.toLowerCase(), `#${ch.minCallId}`)
      }
      root.treeTotalCalls = treeCalls
      root.treeTotalInputTokens = treeIn
      root.treeTotalOutputTokens = treeOut
      root.treeTotalCacheRead = treeCache
      root.endTsMs = maxEnd
      root.allPromptsSearchText = extraSearch.filter(Boolean).join(' ')
    }
  }

  // 默认按最新活跃时间倒序排列
  rootSessions.sort((a, b) => b.endTsMs - a.endTsMs || b.maxCallId - a.maxCallId)
  return rootSessions
}

/** 计算任意选段（主序列子区间 + 可选时间窗内旁路调用）的全套 Token/耗时/L3 指标 */
export function computeSliceMetrics(
  label: string,
  mainSlice: EnrichedTurn[],
  sidecarsInWindow: EnrichedTurn[],
  includeSidecars: boolean,
): SliceMetrics {
  const activeTurns = includeSidecars ? [...mainSlice, ...sidecarsInWindow] : [...mainSlice]
  activeTurns.sort((a, b) => a.node.ts_ms - b.node.ts_ms || a.node.id - b.node.id)
  const nodes = activeTurns.map((t) => t.node)

  if (nodes.length === 0) {
    return {
      label,
      fromCallId: 0,
      toCallId: 0,
      totalCalls: 0,
      mainCalls: 0,
      sidecarCalls: 0,
      completedCalls: 0,
      abortedCalls: 0,
      pendingCalls: 0,
      toolCallTurns: 0,
      finalAnswerTurns: 0,
      parserErrorCalls: 0,
      totalInput: 0,
      totalOutput: 0,
      cacheRead: 0,
      cacheWrite: 0,
      uncachedInput: 0,
      weightedHitRate: null,
      avgTurnHitRate: null,
      wallClockMs: 0,
      apiCumulativeMs: 0,
      activeApiSpanMs: 0,
      toolExecMs: 0,
      userIdleMs: 0,
      activeWorkMs: 0,
      localToolGapMs: 0,
      avgDurationMs: 0,
      p50DurationMs: 0,
      p95DurationMs: 0,
      maxDurationMs: 0,
      l3TtftCount: 0,
      avgTtftMs: null,
      p50TtftMs: null,
      p95TtftMs: null,
      thinkingCount: 0,
      avgThinkingMs: null,
      tpsCount: 0,
      avgOutputTps: null,
      connCoveredCount: 0,
      connReusedCount: 0,
      connReuseRate: null,
      avgNewConnectMs: null,
      abortClientCount: 0,
      abortUpstreamCount: 0,
      abortTimeoutCount: 0,
      wireReqBytes: 0,
      wireRespBytes: 0,
      wireCoveredCount: 0,
      byModel: [],
    }
  }

  let completedCalls = 0
  let abortedCalls = 0
  let pendingCalls = 0
  let toolCallTurns = 0
  let finalAnswerTurns = 0
  let parserErrorCalls = 0

  let totalInput = 0
  let totalOutput = 0
  let cacheRead = 0
  let cacheWrite = 0
  let uncachedInput = 0
  const turnHitRates: number[] = []

  const durations: number[] = []
  let apiCumulativeMs = 0
  const intervals: [number, number][] = []

  const ttfts: number[] = []
  const thinkings: number[] = []
  let tpsOutTokens = 0
  let tpsStreamMs = 0
  let tpsCount = 0

  let connCoveredCount = 0
  let connReusedCount = 0
  const newConnectLatencies: number[] = []

  let abortClientCount = 0
  let abortUpstreamCount = 0
  let abortTimeoutCount = 0

  let wireReqBytes = 0
  let wireRespBytes = 0
  let wireCoveredCount = 0

  const modelMap = new Map<string, { calls: number; inTok: number; outTok: number; cache: number }>()

  for (let idx = 0; idx < nodes.length; idx++) {
    const n = nodes[idx]
    const nextNode = idx + 1 < nodes.length ? nodes[idx + 1] : null
    const acct = nodeTokenAccounting(n)
    totalInput += acct.totalInput
    totalOutput += Math.max(0, n.output_tokens || 0)
    cacheRead += acct.cacheRead
    cacheWrite += acct.cacheWrite
    uncachedInput += acct.uncachedInput
    if (acct.hitRate !== null) turnHitRates.push(acct.hitRate)

    const mKey = n.model || '未记录模型'
    const mEntry = modelMap.get(mKey) ?? { calls: 0, inTok: 0, outTok: 0, cache: 0 }
    mEntry.calls += 1
    mEntry.inTok += acct.totalInput
    mEntry.outTok += Math.max(0, n.output_tokens || 0)
    mEntry.cache += acct.cacheRead
    modelMap.set(mKey, mEntry)

    if (n.parser_errors > 0) parserErrorCalls += 1
    const isPending = n.completeness === 'Pending'
    const isAborted =
      Boolean(n.abort_source) ||
      n.completeness.startsWith('Incomplete') ||
      n.stop_reason === 'interrupted' ||
      n.stop_reason === 'cancelled' ||
      n.stop_reason === 'error' ||
      n.stop_reason === 'failed'
    if (isPending) pendingCalls += 1
    else if (isAborted) abortedCalls += 1
    else completedCalls += 1

    const inferredToolCall =
      isToolStopReason(n.stop_reason) ||
      Boolean(n.tool_preview) ||
      (nextNode !== null &&
        nextNode.prev_row_id === n.id &&
        nextNode.delta_counts.tr > 0)
    if (inferredToolCall) toolCallTurns += 1
    else if (!isPending && !isAborted) finalAnswerTurns += 1

    const dur = Math.max(0, n.duration_ms || 0)
    durations.push(dur)
    apiCumulativeMs += dur
    intervals.push([n.ts_ms, n.ts_ms + dur])

    // L3 指标聚合
    if (n.ttft_ms !== undefined && n.ttft_ms !== null && n.ttft_ms >= 0) {
      ttfts.push(n.ttft_ms)
    }
    if (
      n.ttft_ms !== undefined &&
      n.ttft_ms !== null &&
      n.first_output_ms !== undefined &&
      n.first_output_ms !== null &&
      n.first_output_ms > n.ttft_ms
    ) {
      thinkings.push(n.first_output_ms - n.ttft_ms)
    }
    // output_tokens 统计的是思考 + 正文全部生成 token，其生成时间窗从首字 ttft_ms 起算
    const streamStart = n.ttft_ms ?? n.first_output_ms
    if (
      streamStart !== undefined &&
      streamStart !== null &&
      dur > streamStart + 50 &&
      n.output_tokens > 0
    ) {
      tpsOutTokens += n.output_tokens
      tpsStreamMs += dur - streamStart
      tpsCount += 1
    }
    if (n.conn_reused !== undefined && n.conn_reused !== null) {
      connCoveredCount += 1
      if (n.conn_reused) connReusedCount += 1
      else if (n.connect_ms !== undefined && n.connect_ms !== null) {
        newConnectLatencies.push(n.connect_ms)
      }
    }
    if (n.abort_source === 'client_abort') abortClientCount += 1
    else if (n.abort_source === 'upstream_error') abortUpstreamCount += 1
    else if (n.abort_source === 'timeout') abortTimeoutCount += 1

    if (
      (n.wire_req_bytes !== undefined && n.wire_req_bytes !== null) ||
      (n.wire_resp_bytes !== undefined && n.wire_resp_bytes !== null)
    ) {
      wireCoveredCount += 1
      wireReqBytes += n.wire_req_bytes ?? 0
      wireRespBytes += n.wire_resp_bytes ?? 0
    }
  }

  // 区间合并计算真实活跃 API 跨度，并基于协议不变量（stop_reason + has_user_turn）无阈值拆分「本地工具耗时」与「提问闲置」
  intervals.sort((a, b) => a[0] - b[0] || a[1] - b[1])
  const minStart = intervals[0][0]
  let maxEnd = intervals[0][1]
  const mergedApi: [number, number][] = []
  let curS = intervals[0][0]
  let curE = intervals[0][1]
  for (let i = 1; i < intervals.length; i++) {
    const [s, e] = intervals[i]
    if (e > maxEnd) maxEnd = e
    if (s <= curE) {
      if (e > curE) curE = e
    } else {
      mergedApi.push([curS, curE])
      curS = s
      curE = e
    }
  }
  mergedApi.push([curS, curE])

  let activeApiSpanMs = 0
  for (const [s, e] of mergedApi) activeApiSpanMs += e - s

  const sortedMain = [...mainSlice].sort((a, b) => a.node.ts_ms - b.node.ts_ms || a.node.id - b.node.id)
  let toolExecMs = 0
  let userIdleMs = 0
  let mPtr = 0
  for (let k = 1; k < mergedApi.length; k++) {
    const gStart = mergedApi[k - 1][1]
    const gEnd = mergedApi[k][0]
    const gapLen = gEnd - gStart
    if (gapLen <= 0) continue

    while (mPtr + 1 < sortedMain.length && sortedMain[mPtr + 1].node.ts_ms <= gStart) {
      mPtr++
    }
    const prevMain = sortedMain[mPtr] && sortedMain[mPtr].node.ts_ms <= gStart ? sortedMain[mPtr] : null
    let nextIdx = mPtr
    while (nextIdx < sortedMain.length && sortedMain[nextIdx].node.ts_ms < gEnd) {
      nextIdx++
    }
    const nextMain = nextIdx < sortedMain.length ? sortedMain[nextIdx] : null

    const connected =
      nextMain !== null &&
      (nextMain.node.prev_row_id !== null || Boolean(nextMain.node.causal_parent_id))
    const prevToolStop =
      prevMain !== null &&
      prevMain.node.abort_source !== 'client_abort' &&
      (prevMain.node.stop_reason === 'tool_use' ||
        prevMain.node.stop_reason === 'tool_calls' ||
        (nextMain !== null && !nextMain.node.has_user_turn))

    if (prevMain && nextMain && connected && prevToolStop) {
      toolExecMs += gapLen
    } else {
      userIdleMs += gapLen
    }
  }

  const wallClockMs = Math.max(0, maxEnd - minStart)
  const localToolGapMs = toolExecMs + userIdleMs
  const activeWorkMs = activeApiSpanMs + toolExecMs

  durations.sort((a, b) => a - b)
  ttfts.sort((a, b) => a - b)

  const byModel: SliceModelShare[] = [...modelMap.entries()]
    .sort((a, b) => b[1].inTok - a[1].inTok || b[1].calls - a[1].calls)
    .map(([model, v]) => ({
      model,
      calls: v.calls,
      totalInput: v.inTok,
      outputTokens: v.outTok,
      cacheRead: v.cache,
      hitRate: v.inTok > 0 ? v.cache / v.inTok : null,
    }))

  return {
    label,
    fromCallId: Math.min(...nodes.map((n) => n.id)),
    toCallId: Math.max(...nodes.map((n) => n.id)),
    totalCalls: nodes.length,
    mainCalls: mainSlice.length,
    sidecarCalls: includeSidecars ? sidecarsInWindow.length : 0,
    completedCalls,
    abortedCalls,
    pendingCalls,
    toolCallTurns,
    finalAnswerTurns,
    parserErrorCalls,
    totalInput,
    totalOutput,
    cacheRead,
    cacheWrite,
    uncachedInput,
    weightedHitRate: totalInput > 0 ? cacheRead / totalInput : null,
    avgTurnHitRate:
      turnHitRates.length > 0
        ? turnHitRates.reduce((a, b) => a + b, 0) / turnHitRates.length
        : null,
    wallClockMs,
    apiCumulativeMs,
    activeApiSpanMs,
    toolExecMs,
    userIdleMs,
    activeWorkMs,
    localToolGapMs,
    avgDurationMs: Math.round(apiCumulativeMs / nodes.length),
    p50DurationMs: percentile(durations, 0.5),
    p95DurationMs: percentile(durations, 0.95),
    maxDurationMs: durations[durations.length - 1] ?? 0,
    l3TtftCount: ttfts.length,
    avgTtftMs: ttfts.length > 0 ? Math.round(ttfts.reduce((a, b) => a + b, 0) / ttfts.length) : null,
    p50TtftMs: ttfts.length > 0 ? percentile(ttfts, 0.5) : null,
    p95TtftMs: ttfts.length > 0 ? percentile(ttfts, 0.95) : null,
    thinkingCount: thinkings.length,
    avgThinkingMs:
      thinkings.length > 0
        ? Math.round(thinkings.reduce((a, b) => a + b, 0) / thinkings.length)
        : null,
    tpsCount,
    avgOutputTps: tpsStreamMs > 0 ? tpsOutTokens / (tpsStreamMs / 1000) : null,
    connCoveredCount,
    connReusedCount,
    connReuseRate: connCoveredCount > 0 ? connReusedCount / connCoveredCount : null,
    avgNewConnectMs:
      newConnectLatencies.length > 0
        ? Math.round(newConnectLatencies.reduce((a, b) => a + b, 0) / newConnectLatencies.length)
        : null,
    abortClientCount,
    abortUpstreamCount,
    abortTimeoutCount,
    wireReqBytes,
    wireRespBytes,
    wireCoveredCount,
    byModel,
  }
}

export function fmtBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B'
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

export function generateSliceMarkdownReport(opts: {
  metrics: SliceMetrics
  processName?: string | null
  pid?: number | null
  compacts: CompactEvent[]
  anatomy: SliceAnatomy | null
  locale: 'zh-CN' | 'en-US'
}): string {
  const { metrics: m, processName, pid, compacts, anatomy, locale } = opts
  const zh = locale === 'zh-CN'
  const proc = processName ? `${processLabel(processName)}${pid ? ` (PID ${pid})` : ''}` : (zh ? '全部进程' : 'All processes')
  const pct = (v: number | null) => (v === null ? '—' : `${(v * 100).toFixed(1)}%`)

  const lines: string[] = []
  lines.push(zh ? `## LLM Inspector 选段分析报告（#${m.fromCallId} .. #${m.toCallId}）` : `## LLM Inspector Slice Report (#${m.fromCallId} .. #${m.toCallId})`)
  lines.push('')
  lines.push(`- **${zh ? '进程 / 范围' : 'Process / Scope'}**: \`${proc}\` · \`#${m.fromCallId}..#${m.toCallId}\` (${m.label})`)
  lines.push(`- **${zh ? '调用次数' : 'Calls'}**: ${m.totalCalls} (${zh ? `主线 ${m.mainCalls} / 旁路 ${m.sidecarCalls} · 工具调用轮 ${m.toolCallTurns} / 终答轮 ${m.finalAnswerTurns} · 异常/中断 ${m.abortedCalls}` : `Main ${m.mainCalls} / Sidecar ${m.sidecarCalls} · Tool ${m.toolCallTurns} / Final ${m.finalAnswerTurns} · Aborted ${m.abortedCalls}`})`)
  lines.push(`- **${zh ? 'Token 账单' : 'Token Bill'}**: ${zh ? '总输入' : 'Total In'} **${fmtTokens(m.totalInput)}** (${zh ? '缓存读取' : 'Cache Read'} ${fmtTokens(m.cacheRead)} / ${zh ? '未缓存+写入' : 'Fresh+Write'} ${fmtTokens(m.uncachedInput)}) · ${zh ? '总输出' : 'Total Out'} **${fmtTokens(m.totalOutput)}**`)
  lines.push(`- **${zh ? '缓存命中率' : 'Cache Hit Rate'}**: ${zh ? 'Token 加权' : 'Token-Weighted'} **${pct(m.weightedHitRate)}** (${zh ? '单轮算术均值' : 'Per-Turn Avg'} ${pct(m.avgTurnHitRate)})`)
  lines.push(`- **${zh ? '耗时拆解' : 'Time Breakdown'}**: ${zh ? '有效执行' : 'Active Work'} **${durationLabel(m.activeWorkMs)}** (${zh ? '总时间跨度' : 'Total Span'} ${durationLabel(m.wallClockMs)}) · ${zh ? '模型 API 累计' : 'Model API Sum'} **${durationLabel(m.apiCumulativeMs)}** (Avg ${durationLabel(m.avgDurationMs)} / P50 ${durationLabel(m.p50DurationMs)} / P95 ${durationLabel(m.p95DurationMs)}) · ${zh ? '本地工具' : 'Local Tool'} **${durationLabel(m.toolExecMs)}** · ${zh ? '提问闲置' : 'User Idle'} **${durationLabel(m.userIdleMs)}**`)

  if (m.l3TtftCount > 0 || m.connCoveredCount > 0) {
    lines.push(
      `- **${zh ? '流式与网络指标 (L3)' : 'Streaming & Network (L3)'}**: TTFT Avg ${m.avgTtftMs !== null ? durationLabel(m.avgTtftMs) : '—'} (P95 ${m.p95TtftMs !== null ? durationLabel(m.p95TtftMs) : '—'}) · ${zh ? '思考均值' : 'Avg Thinking'} ${m.avgThinkingMs !== null ? durationLabel(m.avgThinkingMs) : '—'} · TPS ${m.avgOutputTps !== null ? `${m.avgOutputTps.toFixed(1)} tok/s` : '—'} · ${zh ? '连接复用' : 'Conn Reuse'} ${pct(m.connReuseRate)}`,
    )
  }

  if (m.byModel.length > 0) {
    lines.push('')
    lines.push(zh ? '### 模型分布' : '### Model Breakdown')
    lines.push(zh ? '| 模型 | 调用数 | 总输入 | 缓存读取 | 命中率 | 总输出 |' : '| Model | Calls | Total Input | Cache Read | Hit Rate | Output |')
    lines.push('| :--- | ---: | ---: | ---: | ---: | ---: |')
    for (const row of m.byModel) {
      lines.push(`| \`${row.model}\` | ${row.calls} | ${fmtTokens(row.totalInput)} | ${fmtTokens(row.cacheRead)} | ${pct(row.hitRate)} | ${fmtTokens(row.outputTokens)} |`)
    }
  }

  if (compacts.length > 0) {
    lines.push('')
    lines.push(zh ? '### 上下文压缩 (Compacting) 核算' : '### Context Compacting Economics')
    for (const c of compacts) {
      lines.push(
        `- **#${c.beforeCallId} → #${c.afterCallId} (Epoch ${c.fromEpoch} → ${c.toEpoch})**: ${fmtTokens(c.beforeTokens)} → ${fmtTokens(c.afterTokens)} (**${c.compressionRatio.toFixed(1)}×**, -${c.releasedPct.toFixed(1)}%) · ${zh ? `约 ${c.breakEvenTurns} 轮回本，实际续跑 ${c.subsequentTurns} 轮` : `Break-even ~${c.breakEvenTurns} turns, ran ${c.subsequentTurns} turns`} (${c.paidBack ? (zh ? '✅ 已回本' : '✅ Paid back') : (zh ? '⚠️ 未回本' : '⚠️ Pre-break-even')})`,
      )
    }
  }

  if (anatomy && anatomy.total_delta_bytes > 0) {
    lines.push('')
    lines.push(zh ? `### 选段新增内容块体积（共 ${fmtBytes(anatomy.total_delta_bytes)} / ${anatomy.total_delta_blocks} 块）` : `### Slice Delta Payload Anatomy (${fmtBytes(anatomy.total_delta_bytes)} / ${anatomy.total_delta_blocks} blocks)`)
    const nonZero = anatomy.by_type.filter((x) => x.bytes > 0)
    if (nonZero.length > 0) {
      lines.push('- ' + nonZero.map((x) => `\`${x.type_prefix}\` ${fmtBytes(x.bytes)} (${x.count})`).join(' · '))
    }
  }

  return lines.join('\n')
}
