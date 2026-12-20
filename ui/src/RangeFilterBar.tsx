import type { ReactNode } from 'react'
import { Button, DatePicker, Segmented, Select } from 'antd'
import dayjs from 'dayjs'
import { useTranslation } from 'react-i18next'
import i18n from './i18n'

/**
 * #stats 与 #calls 复用的北京时间（UTC+8）范围 + 维度 + 多选过滤器控制栏。
 */

export type Gran = 'day' | 'week' | 'month' | 'year'
export type FilterDim = 'provider' | 'model'
export interface DayAnchor { y: number; m: number; d: number }
export interface SelectOption { value: string; label: string }

/** 北京时间 civil（UTC+8 无夏令时，纯整数运算）。 */
export function civilCN(ms: number): DayAnchor {
  const local = ms + 8 * 3600 * 1000
  const days = Math.floor(local / 86_400_000)
  const z = days + 719_468
  const era = Math.floor(z / 146_097)
  const doe = z - era * 146_097
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36_524) - Math.floor(doe / 146_096)) / 365)
  const y0 = yoe + era * 400
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100))
  const mp = Math.floor((5 * doy + 2) / 153)
  const d = doy - Math.floor((153 * mp + 2) / 5) + 1
  const m = mp < 10 ? mp + 3 : mp - 9
  return { y: m <= 2 ? y0 + 1 : y0, m, d }
}

function daysFromCivil(y: number, m: number, d: number): number {
  const yy = m <= 2 ? y - 1 : y
  const era = Math.floor(yy / 400)
  const yoe = yy - era * 400
  const mp = m > 2 ? m - 3 : m + 9
  const doy = Math.floor((153 * mp + 2) / 5) + d - 1
  return era * 146_097 + yoe * 365 + Math.floor(yoe / 4) - Math.floor(yoe / 100) + doy - 719_468
}

export const dayStartCN = (y: number, m: number, d: number) =>
  daysFromCivil(y, m, d) * 86_400_000 - 8 * 3600 * 1000

/** 范围档位对应的图表分桶粒度（日→按小时，周/月→按天，年→按月） */
export function bucketOfGran(g: Gran): 'hour' | 'day' | 'month' {
  if (g === 'day') return 'hour'
  if (g === 'year') return 'month'
  return 'day'
}

/** 范围档位决定 [fromMs, toMs) 半开区间（北京时间 UTC+8，自然周以周一 00:00 起始） */
export function defaultRange(g: Gran, anchorDay: DayAnchor): [number, number] {
  if (g === 'day') {
    const s = dayStartCN(anchorDay.y, anchorDay.m, anchorDay.d)
    return [s, s + 86_400_000]
  }
  if (g === 'week') {
    const days = daysFromCivil(anchorDay.y, anchorDay.m, anchorDay.d)
    const dow = ((days % 7) + 7 + 3) % 7 // 1970-01-01 为周四 → 周一=0 .. 周日=6
    const monStart = (days - dow) * 86_400_000 - 8 * 3600 * 1000
    return [monStart, monStart + 7 * 86_400_000]
  }
  if (g === 'month') {
    const [ny, nm] = anchorDay.m === 12 ? [anchorDay.y + 1, 1] : [anchorDay.y, anchorDay.m + 1]
    return [dayStartCN(anchorDay.y, anchorDay.m, 1), dayStartCN(ny, nm, 1)]
  }
  return [dayStartCN(anchorDay.y, 1, 1), dayStartCN(anchorDay.y + 1, 1, 1)]
}

export function fmtRangeDay(ms: number): string {
  const c = civilCN(ms)
  return `${c.y}-${String(c.m).padStart(2, '0')}-${String(c.d).padStart(2, '0')}`
}

export function granLabelCN(g: Gran): string {
  if (g === 'day') return i18n.t('range.granDayScope')
  if (g === 'week') return i18n.t('range.granWeekScope')
  if (g === 'month') return i18n.t('range.granMonthScope')
  return i18n.t('range.granYearScope')
}

export interface RangeFilterBarProps {
  gran: Gran
  onGranChange: (g: Gran) => void
  dim: FilterDim
  onDimChange: (d: FilterDim) => void
  anchor: DayAnchor
  onGotoDay: (y: number, m: number, d: number) => void
  range: [number, number]
  selectedProviders: string[]
  onProvidersChange: (v: string[]) => void
  providerOptions: SelectOption[]
  selectedModels: string[]
  onModelsChange: (v: string[]) => void
  modelOptions: SelectOption[]
  extra?: ReactNode
}

export function RangeFilterBar({
  gran, onGranChange, dim, onDimChange, anchor, onGotoDay, range,
  selectedProviders, onProvidersChange, providerOptions,
  selectedModels, onModelsChange, modelOptions, extra,
}: RangeFilterBarProps) {
  const { t } = useTranslation()
  const today = civilCN(Date.now())
  return (
    <div className="dash-controls">
      <Segmented
        value={gran}
        onChange={(v) => onGranChange(v as Gran)}
        options={[
          { label: t('range.day'), value: 'day' },
          { label: t('range.week'), value: 'week' },
          { label: t('range.month'), value: 'month' },
          { label: t('range.year'), value: 'year' },
        ]}
      />
      <Segmented
        value={dim}
        onChange={(v) => onDimChange(v as FilterDim)}
        options={[
          { label: t('range.byModel'), value: 'model' },
          { label: t('range.byProvider'), value: 'provider' },
        ]}
      />
      {dim === 'provider' ? (
        <Select
          mode="multiple"
          size="small"
          allowClear
          maxTagCount={1}
          popupMatchSelectWidth={false}
          placeholder={t('range.allProviders')}
          value={selectedProviders}
          onChange={onProvidersChange}
          options={providerOptions}
          style={{ width: 220, flexShrink: 0 }}
        />
      ) : (
        <Select
          mode="multiple"
          size="small"
          allowClear
          showSearch
          maxTagCount={1}
          popupMatchSelectWidth={false}
          placeholder={t('range.allModels')}
          value={selectedModels}
          onChange={onModelsChange}
          options={modelOptions}
          style={{ width: 240, flexShrink: 0 }}
        />
      )}
      <DatePicker
        size="small"
        value={dayjs(`${anchor.y}-${String(anchor.m).padStart(2, '0')}-${String(anchor.d).padStart(2, '0')}`)}
        onChange={(d) => { if (d) onGotoDay(d.year(), d.month() + 1, d.date()) }}
        disabledDate={(cur) => cur.isAfter(dayjs(), 'day')}
      />
      <Button size="small" onClick={() => onGotoDay(today.y, today.m, today.d)}>{t('range.today')}</Button>
      <span className="dash-range mono">
        {t('range.rangeNote', { from: fmtRangeDay(range[0]), to: fmtRangeDay(range[1]), gran: granLabelCN(gran) })}
      </span>
      {extra}
    </div>
  )
}
