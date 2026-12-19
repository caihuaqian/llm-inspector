import { useMemo, useState, useCallback } from 'react'
import { Input, Button, Tooltip } from 'antd'
import { SearchOutlined, CopyOutlined } from '@ant-design/icons'
import { useTranslation } from 'react-i18next'

/**
 * 交互式 JSON 树：
 * - 字段级折叠（对象/数组节点；默认深节点与长数组折叠）
 * - 关键字搜索：命中路径自动展开 + 高亮 + 计数
 * - 快捷折叠：全部展开 / 全部折叠 / 智能折叠（长文本截断、数组收起）
 */

type Json = string | number | boolean | null | Json[] | { [k: string]: Json }

interface NodeProps {
  k: string | null
  v: Json
  path: string
  collapsed: Set<string>
  toggle: (p: string) => void
  query: string
  matches: Set<string>
}

const LONG_STR = 300

function highlight(text: string, q: string): React.ReactNode {
  if (!q) return text
  const i = text.toLowerCase().indexOf(q.toLowerCase())
  if (i === -1) return text
  return (
    <>
      {text.slice(0, i)}
      <mark>{text.slice(i, i + q.length)}</mark>
      {highlight(text.slice(i + q.length), q)}
    </>
  )
}

function strMatches(text: string, q: string): boolean {
  return !!q && text.toLowerCase().includes(q.toLowerCase())
}

function Node({ k, v, path, collapsed, toggle, query, matches }: NodeProps) {
  const { t } = useTranslation()
  const isObj = v !== null && typeof v === 'object'
  const isCollapsed = collapsed.has(path)
  // 搜索时：命中路径强制展开
  const forceOpen = query !== '' && matches.has(path)
  const open = isObj && !isCollapsed || forceOpen

  const keyNode = k !== null && (
    <span className="jk">{highlight(k, query)}{strMatches(k, query) ? '' : ''}<span className="jd">: </span></span>
  )

  if (!isObj) {
    // 叶子
    if (typeof v === 'string') {
      const tooLong = v.length > LONG_STR && isCollapsed
      return (
        <div className="jrow" data-m={strMatches(v, query) || strMatches(k ?? '', query) ? 1 : undefined}>
          {keyNode}
          <span className="js">
            "{highlight(tooLong ? v.slice(0, 150) + t('json.longTruncated', { count: v.length }) : v, query)}{tooLong && <a onClick={() => toggle(path)}>{t('json.longExpand')}</a>}
            {tooLong ? '' : '"'}
          </span>
        </div>
      )
    }
    return (
      <div className="jrow" data-m={strMatches(String(v), query) ? 1 : undefined}>
        {keyNode}
        <span className={v === null ? 'jb' : typeof v === 'number' ? 'jn' : 'jb'}>{String(v)}</span>
      </div>
    )
  }

  const isArr = Array.isArray(v)
  const entries: [string, Json][] = isArr
    ? (v as Json[]).map((x, i) => [String(i), x])
    : Object.entries(v as { [k: string]: Json })
  const count = entries.length
  const selfHit = strMatches(k ?? '', query)
  const anyHit = query !== '' && (selfHit || [...matches].some((m) => m.startsWith(path + '/')))

  return (
    <div className="jnode">
      <div className="jrow" role="button" tabIndex={0} aria-expanded={!!open}
        aria-label={`${open ? t('json.toggleFold') : t('json.toggleExpand')} ${k ?? t('json.rootNode')}`}
        data-m={anyHit || selfHit ? 1 : undefined} onClick={() => toggle(path)} style={{ cursor: 'pointer' }}
        onKeyDown={(event) => { if (event.key === 'Enter' || event.key === ' ') { event.preventDefault(); toggle(path) } }}>
        <span className="jtoggle">{open ? '▾' : '▸'}</span>
        {keyNode}
        {!open && (
          <span className="jdim">
            {isArr ? `[${count}]` : `{${count}}`}
            {anyHit && <span className="jhit"> · {t('json.hit')}</span>}
          </span>
        )}
      </div>
      {open && (
        <div className="jchildren">
          {entries.map(([ck, cv]) => (
            <Node
              key={ck}
              k={isArr ? null : ck}
              v={cv}
              path={path + '/' + ck}
              collapsed={collapsed}
              toggle={toggle}
              query={query}
              matches={matches}
            />
          ))}
        </div>
      )}
    </div>
  )
}

function walk(v: Json, path: string, q: string, matches: Set<string>, expand: Set<string>) {
  if (v === null || typeof v !== 'object') return
  const isArr = Array.isArray(v)
  const entries: [string, Json][] = isArr
    ? (v as Json[]).map((x, i) => [String(i), x])
    : Object.entries(v as { [k: string]: Json })
  for (const [ck, cv] of entries) {
    const p = path + '/' + ck
    const hit = (typeof cv === 'string' && strMatches(cv, q)) || (!isArr && strMatches(ck, q))
      || (typeof cv === 'number' && strMatches(String(cv), q))
    if (hit) {
      matches.add(p)
      expand.add(path) // 父链展开
      let cur = path
      while (cur) {
        expand.add(cur)
        const idx = cur.lastIndexOf('/')
        cur = idx <= 0 ? '' : cur.slice(0, idx)
      }
    }
    walk(cv, p, q, matches, expand)
  }
}

/** 默认折叠集：数组 >8 项、对象 >12 键、深度 > 2 */
function defaultCollapsed(v: Json, path: string, depth: number, out: Set<string>) {
  if (v === null || typeof v !== 'object') return
  const isArr = Array.isArray(v)
  const n = isArr ? (v as Json[]).length : Object.keys(v as object).length
  if (depth >= 1 && ((isArr && n > 8) || (!isArr && n > 12) || depth > 3)) {
    out.add(path)
  }
  const entries: [string, Json][] = isArr
    ? (v as Json[]).map((x, i) => [String(i), x])
    : Object.entries(v as { [k: string]: Json })
  for (const [ck, cv] of entries) defaultCollapsed(cv, path + '/' + ck, depth + 1, out)
}

export function JsonView({ text, name }: { text: string; name: string }) {
  const { t } = useTranslation()
  const data = useMemo<Json | null>(() => {
    try { return JSON.parse(text) } catch { return null }
  }, [text])
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set())
  const [query, setQuery] = useState('')
  const [searchTick, setSearchTick] = useState(0) // 搜索后重算默认折叠
  const [initializedFor, setInitializedFor] = useState('')

  // 换内容时重置为智能默认折叠（只在无搜索时）
  if (initializedFor !== text && !query) {
    const dc = new Set<string>()
    if (data !== null) defaultCollapsed(data, '', 0, dc)
    // 长字符串路径也默认折叠
    setCollapsed(dc)
    setInitializedFor(text)
  }

  const { matches, expand } = useMemo(() => {
    const m = new Set<string>(), e = new Set<string>()
    if (data !== null && query) walk(data, '', query, m, e)
    return { matches: m, expand: e }
  }, [data, query, searchTick])

  const toggle = useCallback((p: string) => {
    setCollapsed((prev) => {
      const next = new Set(prev)
      if (next.has(p)) next.delete(p); else next.add(p)
      return next
    })
  }, [])

  const collapseAll = () => {
    const all = new Set<string>()
    const rec = (v: Json, p: string) => {
      if (v !== null && typeof v === 'object') {
        all.add(p)
        const es = Array.isArray(v) ? (v as Json[]).map((x, i) => [String(i), x]) : Object.entries(v)
        for (const [c, cv] of es) rec(cv, p + '/' + c)
      }
    }
    if (data !== null) rec(data, '')
    setCollapsed(all)
  }

  const expandAll = () => setCollapsed(new Set())
  const smartCollapse = () => {
    const dc = new Set<string>()
    if (data !== null) defaultCollapsed(data, '', 0, dc)
    setCollapsed(dc)
  }

  if (data === null) {
    return <pre className="json-view">{text}</pre>
  }

  const effectiveCollapsed = query ? new Set([...collapsed].filter((p) => !expand.has(p))) : collapsed

  return (
    <div className="jtree-wrap">
      <div className="jtoolbar">
        <Input
          size="small" allowClear
          prefix={<SearchOutlined />}
          placeholder={t('json.searchPlaceholder', { name })}
          aria-label={t('json.searchAria', { name })}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onPressEnter={() => setSearchTick((t) => t + 1)}
          style={{ width: 220 }}
        />
        {query && <span className="jhit-count">{t('json.matchCount', { count: matches.size })}</span>}
        <span className="jspacer" />
        <Tooltip title={t('json.smartTip')}><Button size="small" onClick={smartCollapse}>{t('json.smart')}</Button></Tooltip>
        <Tooltip title={t('json.expandAllTip')}><Button size="small" onClick={expandAll}>{t('json.expandAll')}</Button></Tooltip>
        <Tooltip title={t('json.collapseAllTip')}><Button size="small" onClick={collapseAll}>{t('json.collapseAll')}</Button></Tooltip>
        <Tooltip title={t('json.copyRaw')}><Button aria-label={t('json.copyRaw')} size="small" icon={<CopyOutlined />} onClick={() => navigator.clipboard?.writeText(text)} /></Tooltip>
      </div>
      <div className="jtree">
        <Node k={null} v={data} path="" collapsed={effectiveCollapsed} toggle={toggle} query={query} matches={matches} />
      </div>
    </div>
  )
}
