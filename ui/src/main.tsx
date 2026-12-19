import React from 'react'
import ReactDOM from 'react-dom/client'
import { ConfigProvider } from 'antd'
import zhCN from 'antd/locale/zh_CN'
import enUS from 'antd/locale/en_US'
import { useTranslation } from 'react-i18next'
import './i18n'
import { normalizeLocale } from './i18n'
import App from './App'
import './index.css'

function Root() {
  const { i18n } = useTranslation()
  const locale = normalizeLocale(i18n.resolvedLanguage ?? i18n.language)
  return (
    <ConfigProvider
      locale={locale === 'en-US' ? enUS : zhCN}
      theme={{
        token: {
          colorBgBase: '#ffffff',
          colorBgLayout: '#f5f7fb',
          colorBgContainer: '#ffffff',
          colorBgElevated: '#ffffff',
          colorBorder: '#dbe2ed',
          colorBorderSecondary: '#e9edf4',
          colorText: '#17243b',
          colorTextSecondary: '#53627b',
          colorTextPlaceholder: '#69768b',
          colorPrimary: '#1d45a8',
          colorSuccess: '#237754',
          colorWarning: '#a46614',
          colorError: '#b84040',
          borderRadius: 8,
          fontSize: 14,
          controlHeight: 36,
          fontFamily:
            "-apple-system, BlinkMacSystemFont, 'Segoe UI', 'PingFang SC', 'Microsoft YaHei', sans-serif",
        },
        components: {
          Table: { headerBg: '#f8f9fc', headerColor: '#53627b', rowHoverBg: '#f3f7ff', cellPaddingBlock: 17, cellPaddingInline: 18 },
          Segmented: { trackBg: '#f0f3f8', itemSelectedColor: '#1d45a8', itemHoverColor: '#1d45a8', borderRadius: 7 },
          Drawer: { footerPaddingBlock: 16 },
          Tabs: { titleFontSize: 14, horizontalItemGutter: 28 },
        },
      }}
    >
      <App />
    </ConfigProvider>
  )
}

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <Root />
  </React.StrictMode>,
)
