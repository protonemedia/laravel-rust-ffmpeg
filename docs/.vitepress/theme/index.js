import { createInertiaUiTheme } from '@inertiaui/docs-theme'
import { useRoute } from 'vitepress'
import DefaultTheme from 'vitepress/theme'

import './style.css'
import '@inertiaui/docs-theme/base.css'

export default createInertiaUiTheme(DefaultTheme, {
    codeGroupStorageKey: 'inertiauiFfmpegCodeGroupTab',
    useRoute,
})
