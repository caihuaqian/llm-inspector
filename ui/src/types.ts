export interface CallRow {
  id: number
  flow_id: number
  ts_ms: number
  pid: number | null
  process_name: string | null
  provider: string
  model: string
  input_tokens: number
  output_tokens: number
  cache_read: number
  cache_write: number
  stop_reason: string | null
  parser_errors: number
  completeness: string
  duration_ms: number
}

export interface CallDetail extends CallRow {
  destination: string | null
  cache_read_in_input: boolean
  content_preview: string | null
  request_blob_ref: string | null
  response_blob_ref: string | null
  raw_events_ref: string | null
}

export interface ProviderSummary {
  provider: string
  calls: number
  input_tokens: number
  output_tokens: number
  cache_read: number
  avg_duration_ms: number
}

/** 47 号 B：模型汇总行（表 + CSV）。 */
export interface ModelSummary {
  model: string
  providers: string
  calls: number
  input_tokens: number
  output_tokens: number
  cache_read: number
  avg_duration_ms: number
}

/** 44 号：统一范围统计（47 号：series = provider 或 model 维度）。 */
export interface RangeStats {
  bucket: string
  from_ms: number
  to_ms: number
  timezone: string
  totals: { calls: number; input_tokens: number; output_tokens: number; cache_read: number }
  rows: { bucket: string; series: string; calls: number; input_tokens: number; output_tokens: number; cache_read: number }[]
}

/** 47 号 B：/api/model-summary 响应。 */
export interface ModelSummaryResp {
  rows: ModelSummary[]
  cache_hit: { num: number; denom: number }
}

/** 53 号：监听规则（结构化；旧字符串形态 = 路径子串） */
export type RuleMode = 'name' | 'path' | 'pid'
export interface FilterRule {
  mode: RuleMode
  value: string
  exclude?: boolean
}
export type FilterSpec = string | FilterRule

/** 47 号 / 48 号：运行配置（#settings 页）。 */
export interface RuntimeConfig {
  version: number
  filters: FilterSpec[]
  unknown: 'sample' | 'full' | 'off'
  redact: boolean
  record_host: string
  plugins: { id: string; enabled: boolean; reload_token: number }[]
}

export interface PluginState {
  id: string
  name: string
  api_version: number
  domains: string
  loaded: boolean
  enabled: boolean
  error: string | null
}

export interface RuntimeConfigResp {
  saved: RuntimeConfig | null
  applied: {
    version: number
    applied_at: number
    filters: string[]
    unknown: string
    redact: boolean
    record_host: string
    plugins: PluginState[]
  } | null
}
