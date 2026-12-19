import i18n from 'i18next'
import { initReactI18next } from 'react-i18next'
import LanguageDetector from 'i18next-browser-languagedetector'
import dayjs from 'dayjs'
import 'dayjs/locale/zh-cn'
import zhCN from './locales/zh-CN.json'
import enUS from './locales/en-US.json'

export type AppLocale = 'zh-CN' | 'en-US'

export const STORAGE_KEY = 'lis.locale'

export function normalizeLocale(lng?: string | null): AppLocale {
  return lng && lng.toLowerCase().startsWith('en') ? 'en-US' : 'zh-CN'
}

function applyLocaleSideEffects(lng: string) {
  const norm = normalizeLocale(lng)
  dayjs.locale(norm === 'en-US' ? 'en' : 'zh-cn')
  if (typeof document !== 'undefined') {
    document.documentElement.lang = norm
  }
}

void i18n
  .use(LanguageDetector)
  .use(initReactI18next)
  .init({
    resources: {
      'zh-CN': { translation: zhCN },
      'en-US': { translation: enUS },
    },
    fallbackLng: {
      en: ['en-US'],
      zh: ['zh-CN'],
      default: ['zh-CN'],
    },
    supportedLngs: ['zh-CN', 'en-US'],
    load: 'currentOnly',
    interpolation: {
      escapeValue: false,
    },
    detection: {
      order: ['localStorage', 'navigator'],
      lookupLocalStorage: STORAGE_KEY,
      caches: ['localStorage'],
      convertDetectedLanguage: (lng) => normalizeLocale(lng),
    },
  })

applyLocaleSideEffects(i18n.resolvedLanguage ?? i18n.language)
i18n.on('languageChanged', applyLocaleSideEffects)

export default i18n
