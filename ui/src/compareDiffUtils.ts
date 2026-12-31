import type { CallSequence, SequenceBlock } from './types'

// ─── Base64 安全折叠与块可读格式化 ──────────────────────────────────────────────

export function scrubInlineBase64(text: string): string {
  if (!text || text.length < 600 || !text.includes('"data"')) return text || ''
  return text.replace(/"data"\s*:\s*"([A-Za-z0-9+/=\r\n]{512,})"/g, (_m, b64: string) => {
    const kib = Math.round(((b64.length * 3) / 4) / 1024)
    return `"data": "[base64 omitted: ${b64.length.toLocaleString()} chars (~${kib} KiB)]"`
  })
}

export interface ToolDiffSummary {
  beforeCount: number
  afterCount: number
  added: string[]
  removed: string[]
  modified: string[]
  reordered: boolean
}

function parseToolsArray(raw: string): Array<{ name: string; serialized: string }> | null {
  try {
    const parsed = JSON.parse(raw)
    if (!Array.isArray(parsed) || parsed.length === 0) return null
    const out: Array<{ name: string; serialized: string }> = []
    for (const item of parsed) {
      if (!item || typeof item !== 'object') return null
      const name = item.function?.name ?? item.name
      if (typeof name !== 'string' || !name) return null
      out.push({ name, serialized: JSON.stringify(item) })
    }
    return out
  } catch {
    return null
  }
}

export function summarizeToolsDiff(beforeRaw: string, afterRaw: string): ToolDiffSummary | null {
  const bTools = parseToolsArray(beforeRaw)
  const aTools = parseToolsArray(afterRaw)
  if (!bTools || !aTools) return null

  const bMap = new Map<string, string>()
  for (const t of bTools) bMap.set(t.name, t.serialized)
  const aMap = new Map<string, string>()
  for (const t of aTools) aMap.set(t.name, t.serialized)

  const added: string[] = []
  const removed: string[] = []
  const modified: string[] = []

  for (const t of aTools) {
    if (!bMap.has(t.name)) added.push(t.name)
    else if (bMap.get(t.name) !== t.serialized) modified.push(t.name)
  }
  for (const t of bTools) {
    if (!aMap.has(t.name)) removed.push(t.name)
  }

  const commonBefore = bTools.map((t) => t.name).filter((n) => aMap.has(n))
  const commonAfter = aTools.map((t) => t.name).filter((n) => bMap.has(n))
  const reordered =
    commonBefore.length === commonAfter.length &&
    commonBefore.some((n, idx) => n !== commonAfter[idx])

  return {
    beforeCount: bTools.length,
    afterCount: aTools.length,
    added,
    removed,
    modified,
    reordered,
  }
}

/** 将原始 JSON 内容块格式化为适合逐行对比的多行可读文本（展开单行大 JSON / 解包纯文本） */
export function formatBlockTextForDiff(raw: string): string {
  const clean = scrubInlineBase64(raw)
  try {
    const val = JSON.parse(clean)
    if (typeof val === 'string') return val
    if (val && typeof val === 'object' && !Array.isArray(val)) {
      const keys = Object.keys(val)
      if (keys.length === 1 && typeof val.text === 'string') return val.text
      if (keys.length === 1 && typeof val.input_text === 'string') return val.input_text
      if (
        keys.length === 1 &&
        Array.isArray(val.parts) &&
        val.parts.every((p: unknown) => p && typeof p === 'object' && Object.keys(p as object).length === 1 && typeof (p as { text?: unknown }).text === 'string')
      ) {
        return val.parts.map((p: { text: string }) => p.text).join('\n\n')
      }
    }
    return JSON.stringify(val, null, 2)
  } catch {
    return clean
  }
}

// ─── 逐行 + 行内字符级高亮对比（支持相同上下文自动折叠） ────────────────────────

export interface InlineCharDiff {
  prefix: string
  delMid: string
  addMid: string
  suffix: string
}

export function splitInlineCharDiff(left: string, right: string): InlineCharDiff {
  let p = 0
  const minLen = Math.min(left.length, right.length)
  while (p < minLen && left.charCodeAt(p) === right.charCodeAt(p)) p++

  let s = 0
  while (
    s < minLen - p &&
    left.charCodeAt(left.length - 1 - s) === right.charCodeAt(right.length - 1 - s)
  ) {
    s++
  }

  return {
    prefix: left.slice(0, p),
    delMid: left.slice(p, left.length - s),
    addMid: right.slice(p, right.length - s),
    suffix: s > 0 ? left.slice(left.length - s) : '',
  }
}

export interface DiffLinePair {
  kind: 'same' | 'change'
  leftNo?: number
  leftText?: string
  rightNo?: number
  rightText?: string
  charDiff?: InlineCharDiff
}

export type DisplayDiffChunk =
  | { kind: 'row'; row: DiffLinePair; key: string }
  | {
      kind: 'fold'
      key: string
      count: number
      leftStart: number
      leftEnd: number
      rightStart: number
      rightEnd: number
      rows: DiffLinePair[]
    }

export function buildLineDiffChunks(
  beforeRaw: string,
  afterRaw: string,
  contextLines = 3,
): {
  pairs: DiffLinePair[]
  chunks: DisplayDiffChunk[]
  changedLineCount: number
  sameLineCount: number
} {
  const leftFmt = formatBlockTextForDiff(beforeRaw)
  const rightFmt = formatBlockTextForDiff(afterRaw)
  const A = leftFmt.split('\n')
  const B = rightFmt.split('\n')

  let p = 0
  const minLen = Math.min(A.length, B.length)
  while (p < minLen && A[p] === B[p]) p++

  let s = 0
  while (s < minLen - p && A[A.length - 1 - s] === B[B.length - 1 - s]) s++

  const pairs: DiffLinePair[] = []
  for (let i = 0; i < p; i++) {
    pairs.push({ kind: 'same', leftNo: i + 1, leftText: A[i], rightNo: i + 1, rightText: B[i] })
  }

  const midA = A.slice(p, A.length - s)
  const midB = B.slice(p, B.length - s)

  const pushUnmatchedRun = (dels: Array<{ no: number; txt: string }>, adds: Array<{ no: number; txt: string }>) => {
    const pairLen = Math.max(dels.length, adds.length)
    for (let k = 0; k < pairLen; k++) {
      const d = dels[k]
      const a = adds[k]
      const charDiff = d && a && d.txt.length + a.txt.length <= 2400 ? splitInlineCharDiff(d.txt, a.txt) : undefined
      pairs.push({
        kind: 'change',
        leftNo: d?.no,
        leftText: d?.txt,
        rightNo: a?.no,
        rightText: a?.txt,
        charDiff,
      })
    }
  }

  if (midA.length > 0 || midB.length > 0) {
    if (midA.length * midB.length <= 360_000) {
      // 标准 LCS 动态规划（精确对齐中间未变行）
      const m = midA.length
      const n = midB.length
      const dp = new Int32Array((m + 1) * (n + 1))
      const W = n + 1
      for (let i = m - 1; i >= 0; i--) {
        for (let j = n - 1; j >= 0; j--) {
          dp[i * W + j] =
            midA[i] === midB[j]
              ? dp[(i + 1) * W + (j + 1)] + 1
              : Math.max(dp[(i + 1) * W + j], dp[i * W + (j + 1)])
        }
      }
      let i = 0
      let j = 0
      let delBuf: Array<{ no: number; txt: string }> = []
      let addBuf: Array<{ no: number; txt: string }> = []
      while (i < m && j < n) {
        if (midA[i] === midB[j]) {
          if (delBuf.length > 0 || addBuf.length > 0) {
            pushUnmatchedRun(delBuf, addBuf)
            delBuf = []
            addBuf = []
          }
          pairs.push({
            kind: 'same',
            leftNo: p + i + 1,
            leftText: midA[i],
            rightNo: p + j + 1,
            rightText: midB[j],
          })
          i++
          j++
        } else if (dp[(i + 1) * W + j] >= dp[i * W + (j + 1)]) {
          delBuf.push({ no: p + i + 1, txt: midA[i] })
          i++
        } else {
          addBuf.push({ no: p + j + 1, txt: midB[j] })
          j++
        }
      }
      while (i < m) {
        delBuf.push({ no: p + i + 1, txt: midA[i] })
        i++
      }
      while (j < n) {
        addBuf.push({ no: p + j + 1, txt: midB[j] })
        j++
      }
      if (delBuf.length > 0 || addBuf.length > 0) {
        pushUnmatchedRun(delBuf, addBuf)
      }
    } else {
      pushUnmatchedRun(
        midA.map((txt, idx) => ({ no: p + idx + 1, txt })),
        midB.map((txt, idx) => ({ no: p + idx + 1, txt })),
      )
    }
  }

  for (let i = 0; i < s; i++) {
    const li = A.length - s + i
    const ri = B.length - s + i
    pairs.push({ kind: 'same', leftNo: li + 1, leftText: A[li], rightNo: ri + 1, rightText: B[ri] })
  }

  let changedLineCount = 0
  let sameLineCount = 0
  for (const pr of pairs) {
    if (pr.kind === 'same') sameLineCount++
    else changedLineCount++
  }

  // 构建带上下文保留（前后各 contextLines 行）的折叠块
  const chunks: DisplayDiffChunk[] = []
  let idx = 0
  while (idx < pairs.length) {
    if (pairs[idx].kind !== 'same') {
      chunks.push({ kind: 'row', row: pairs[idx], key: `r-${idx}` })
      idx++
      continue
    }
    let runEnd = idx
    while (runEnd < pairs.length && pairs[runEnd].kind === 'same') runEnd++
    const runLen = runEnd - idx
    const isLeading = idx === 0
    const isTrailing = runEnd === pairs.length
    const keepHead = isLeading ? 0 : contextLines
    const keepTail = isTrailing ? 0 : contextLines

    if (runLen > keepHead + keepTail + 2) {
      for (let k = idx; k < idx + keepHead; k++) {
        chunks.push({ kind: 'row', row: pairs[k], key: `r-${k}` })
      }
      const foldStart = idx + keepHead
      const foldEnd = runEnd - keepTail
      const foldSlice = pairs.slice(foldStart, foldEnd)
      chunks.push({
        kind: 'fold',
        key: `f-${foldStart}-${foldEnd}`,
        count: foldSlice.length,
        leftStart: foldSlice[0]?.leftNo ?? 1,
        leftEnd: foldSlice[foldSlice.length - 1]?.leftNo ?? 1,
        rightStart: foldSlice[0]?.rightNo ?? 1,
        rightEnd: foldSlice[foldSlice.length - 1]?.rightNo ?? 1,
        rows: foldSlice,
      })
      for (let k = foldEnd; k < runEnd; k++) {
        chunks.push({ kind: 'row', row: pairs[k], key: `r-${k}` })
      }
    } else {
      for (let k = idx; k < runEnd; k++) {
        chunks.push({ kind: 'row', row: pairs[k], key: `r-${k}` })
      }
    }
    idx = runEnd
  }

  return { pairs, chunks, changedLineCount, sameLineCount }
}

// ─── 双轮完整物化请求块序列的确定性 content_id LCS 对齐 ──────────────────────────

export type AlignedBlockRow =
  | { kind: 'same'; key: string; left: SequenceBlock; right: SequenceBlock }
  | { kind: 'modified'; key: string; left: SequenceBlock; right: SequenceBlock }
  | { kind: 'removed'; key: string; left: SequenceBlock }
  | { kind: 'added'; key: string; right: SequenceBlock }

export type AlignedSequenceChunk =
  | { kind: 'item'; row: AlignedBlockRow; key: string }
  | {
      kind: 'same_group'
      key: string
      rows: Array<{ kind: 'same'; key: string; left: SequenceBlock; right: SequenceBlock }>
      leftRange: [number, number]
      rightRange: [number, number]
      indexDelta: number
      typeSummary: string
    }

export interface SequenceAlignmentResult {
  rows: AlignedBlockRow[]
  foldedChunks: AlignedSequenceChunk[]
  sameCount: number
  shiftedSameCount: number
  modifiedCount: number
  removedCount: number
  addedCount: number
  firstDiffRowIndex: number
}

function summarizeTypeCounts(blocks: SequenceBlock[]): string {
  const m = new Map<string, number>()
  for (const b of blocks) {
    m.set(b.block_type, (m.get(b.block_type) ?? 0) + 1)
  }
  return [...m.entries()]
    .map(([k, v]) => `${k.replace('_', '')}×${v}`)
    .join(', ')
}

export function alignCallSequences(
  leftSeq: CallSequence | null,
  rightSeq: CallSequence | null,
): SequenceAlignmentResult | null {
  if (!leftSeq || !rightSeq) return null
  const L = leftSeq.request_blocks
  const R = rightSeq.request_blocks
  const m = L.length
  const n = R.length

  // content_id 已经是确定性 SHA-256，精确 LCS 即可零启发式还原块级增删改与位移
  const W = n + 1
  const dp = new Int32Array((m + 1) * (n + 1))
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      dp[i * W + j] =
        L[i].content_id === R[j].content_id
          ? dp[(i + 1) * W + (j + 1)] + 1
          : Math.max(dp[(i + 1) * W + j], dp[i * W + (j + 1)])
    }
  }

  const anchors: Array<[number, number]> = []
  let i = 0
  let j = 0
  while (i < m && j < n) {
    if (L[i].content_id === R[j].content_id) {
      anchors.push([i, j])
      i++
      j++
    } else if (dp[(i + 1) * W + j] >= dp[i * W + (j + 1)]) {
      i++
    } else {
      j++
    }
  }
  anchors.push([m, n])

  const rows: AlignedBlockRow[] = []
  let pL = 0
  let pR = 0

  for (const [aL, aR] of anchors) {
    const subL = L.slice(pL, aL)
    const subR = R.slice(pR, aR)

    // 在两个相同锚点之间的未匹配区间中，按顺序将同类型块（如 #0 tl_ ↔ #0 tl_，或同位 sy_/ur_）配对为 modified
    let uL = 0
    let uR = 0
    while (uL < subL.length && uR < subR.length) {
      if (subL[uL].block_type === subR[uR].block_type) {
        rows.push({
          kind: 'modified',
          key: `mod-${subL[uL].index}-${subR[uR].index}`,
          left: subL[uL],
          right: subR[uR],
        })
        uL++
        uR++
      } else {
        break
      }
    }
    while (uL < subL.length) {
      rows.push({ kind: 'removed', key: `rem-${subL[uL].index}`, left: subL[uL] })
      uL++
    }
    while (uR < subR.length) {
      rows.push({ kind: 'added', key: `add-${subR[uR].index}`, right: subR[uR] })
      uR++
    }

    if (aL < m && aR < n) {
      rows.push({
        kind: 'same',
        key: `same-${L[aL].index}-${R[aR].index}`,
        left: L[aL],
        right: R[aR],
      })
    }
    pL = aL + 1
    pR = aR + 1
  }

  let sameCount = 0
  let shiftedSameCount = 0
  let modifiedCount = 0
  let removedCount = 0
  let addedCount = 0
  let firstDiffRowIndex = -1

  rows.forEach((r, idx) => {
    if (r.kind === 'same') {
      sameCount++
      if (r.left.index !== r.right.index) shiftedSameCount++
    } else {
      if (firstDiffRowIndex < 0) firstDiffRowIndex = idx
      if (r.kind === 'modified') modifiedCount++
      else if (r.kind === 'removed') removedCount++
      else if (r.kind === 'added') addedCount++
    }
  })

  // 将连续的 same 块聚合成可一键展开的折叠组（≥2 块即折叠，首尾全自动归拢，第一时间聚焦差异块）
  const foldedChunks: AlignedSequenceChunk[] = []
  let k = 0
  while (k < rows.length) {
    const cur = rows[k]
    if (cur.kind !== 'same') {
      foldedChunks.push({ kind: 'item', row: cur, key: cur.key })
      k++
      continue
    }
    const sameRun: Array<{ kind: 'same'; key: string; left: SequenceBlock; right: SequenceBlock }> = []
    while (k < rows.length && rows[k].kind === 'same') {
      sameRun.push(rows[k] as { kind: 'same'; key: string; left: SequenceBlock; right: SequenceBlock })
      k++
    }
    if (sameRun.length >= 2) {
      const first = sameRun[0]
      const last = sameRun[sameRun.length - 1]
      foldedChunks.push({
        kind: 'same_group',
        key: `sg-${first.left.index}-${last.left.index}-${first.right.index}`,
        rows: sameRun,
        leftRange: [first.left.index, last.left.index],
        rightRange: [first.right.index, last.right.index],
        indexDelta: first.right.index - first.left.index,
        typeSummary: summarizeTypeCounts(sameRun.map((x) => x.left)),
      })
    } else {
      foldedChunks.push({ kind: 'item', row: sameRun[0], key: sameRun[0].key })
    }
  }

  return {
    rows,
    foldedChunks,
    sameCount,
    shiftedSameCount,
    modifiedCount,
    removedCount,
    addedCount,
    firstDiffRowIndex,
  }
}
