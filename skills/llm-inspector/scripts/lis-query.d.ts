export function fmtBytes(bytes: number): string;
export function fmtTokens(n?: number): string;
export function fmtMs(ms?: number | null): string;
export function fmtTime(tsMs?: number | null, withDate?: boolean): string;
export function procShort(p?: string | null): string;
export function scrubLargeBase64(text: string): string;
export function extractCleanUserPrompt(raw: string): string;

export interface TokenAccounting {
  totalInput: number;
  cacheRead: number;
  cacheWrite: number;
  uncachedInput: number;
  hitRate: number | null;
  output: number;
}
export function tokenAccounting(row: Record<string, unknown>): TokenAccounting;

export interface CallsQueryFilter {
  limit?: number;
  before?: number;
  fromMs?: number;
  toMs?: number;
  fromId?: number;
  toId?: number;
  pid?: number;
  process?: string;
  model?: string;
  provider?: string;
  q?: string;
}

export class LisClient {
  apiUrl: string;
  dataDir: string;
  constructor(opts?: { apiUrl?: string; dataDir?: string });
  httpRequest(method: string, reqPath: string, bodyObj?: unknown, timeoutMs?: number): Promise<string>;
  getJson<T = any>(reqPath: string, timeoutMs?: number): Promise<T>;
  postJson<T = any>(reqPath: string, bodyObj: unknown, timeoutMs?: number): Promise<T>;
  ensureMode(): Promise<'http' | 'sqlite'>;
  readBlobLocal(cid: string): string | null;
  blobSizeLocal(cid: string): number | null;
  readBlobText(cid: string): Promise<string | null>;
  resolveProcessNames(procInput?: string): Promise<string[]>;
  fetchStatus(): Promise<any>;
  fetchFacets(fromMs?: number, toMs?: number): Promise<any>;
  fetchCalls(filter?: CallsQueryFilter): Promise<any[]>;
  fetchCallDetail(id: number): Promise<any>;
  fetchCallContent(id: number): Promise<any>;
  fetchAnalyticsNodes(filter?: CallsQueryFilter): Promise<any[]>;
  fetchCacheDiff(id: number): Promise<any>;
  fetchSliceAnatomy(req: { call_ids?: number[]; from_id?: number; to_id?: number }): Promise<any>;
  fetchModelSummary(fromMs?: number, toMs?: number): Promise<any>;
}

export function buildPidBlindSessions(rawNodes: any[]): any[];
export function analyzeSingleCallFullContext(client: LisClient, callId: number, topN?: number): Promise<any>;
