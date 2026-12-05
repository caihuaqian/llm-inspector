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

/** 44 号：统一范围统计。 */
export interface RangeStats {
  bucket: string
  from_ms: number
  to_ms: number
  timezone: string
  totals: { calls: number; input_tokens: number; output_tokens: number; cache_read: number }
  rows: { bucket: string; provider: string; calls: number; input_tokens: number; output_tokens: number; cache_read: number }[]
}
