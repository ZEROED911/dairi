import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { getCurrentWebview } from '@tauri-apps/api/webview'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { ask, open, save } from '@tauri-apps/plugin-dialog'
import {
  advancedEngineFields,
  allowsNative,
  renderDimensions,
  advancedGroup,
  advancedGroups,
  advancedOverrideFields,
  autoCenterOptions,
  friendlyDescriptions,
  gameTabLaunchFields,
  dualsenseFields,
  gameTabPathKeys,
  graphicsTabFields,
  icons,
  isBinarySwitchDef,
  keybindGroups,
  launchFields,
  pathFields,
  postfxFields,
  worldFields,
  promptStyleOptions,
  runtimeHighlights,
  segmentedTitleControls,
  settingsTabs,
  sprintModeOptions,
  upscalingTabFields,
  perfPresets,
  activePerfPreset,
  type PerfPreset,
  type LaunchFieldMeta,
  type SegmentedOption,
} from './controls'
import { getLanguage, LAUNCHER_LANGUAGES, setLanguage, t } from './i18n'
import {
  applyThemeToDocument,
  buildThemeForPreset,
  contrastInkForHex,
  CORE_TOKEN_KEYS,
  detectActivePreset,
  formatCssTokensSnippet,
  getPreset,
  hasCustomTokenOverrides,
  isValidHex,
  normalizeHex,
  PALETTE_PRESETS,
  resolveEffectiveTokens,
  THEME_TOKENS,
} from './palette'
import type {
  AutoCenterMode,
  AutoTuneResult,
  SessionTune,
  TuneReason,
  BackdropMode,
  BenchmarkHistory,
  Bindings,
  BindingsPayload,
  Bootstrap,
  Config,
  CrashReport,
  Definition,
  Hardware,
  LaunchOptions,
  LiveTelemetry,
  LogFilter,
  LogLine,
  ModsStatus,
  Package,
  PathCheckState,
  Paths,
  PresetId,
  ProcessKind,
  ProcessStatus,
  PromptStyle,
  RuntimeProgress,
  SaveSource,
  SessionAnalysis,
  SetupCheck,
  SettingsTab,
  ShaderStats,
  SprintMode,
  LastGoodInfo,
  StorageInfo,
  StoredLogLine,
  StreamingHealth,
  Tab,
  UpdateInfo,
  UpdateProgress,
  Values,
} from './types'
import { backendText } from './backend-text'
import heroBackdropUrl from './assets/dairi-hero.jpg'
import './theme.css'
import './style.css'
import './shell.css'

type NavId = 'Play' | 'Graphics' | 'Controls' | 'Mods' | 'Runtimes' | 'Setup' | 'Settings' | 'Console'

const TOP_NAV: { id: NavId; label: string; icon: string; primary: boolean }[] = [
  { id: 'Play', label: 'Play', icon: icons.play, primary: true },
  { id: 'Graphics', label: 'Graphics', icon: icons.spark, primary: true },
  { id: 'Controls', label: 'Controls', icon: icons.controls, primary: true },
  { id: 'Mods', label: 'Mods', icon: icons.mods, primary: true },
  { id: 'Runtimes', label: 'Runtimes', icon: icons.runtimes, primary: true },
  { id: 'Settings', label: 'Settings', icon: icons.settings, primary: true },
  { id: 'Setup', label: 'PC Setup', icon: icons.setup, primary: false },
  { id: 'Console', label: 'Console', icon: icons.console, primary: false },
]

const TITLE_CASE: Values = {
  default: 'Auto',
  borderless: 'Borderless',
  windowed: 'Windowed',
  dlss: 'DLSS',
  fsr: 'FSR',
  xess: 'XeSS',
  rcas: 'RCAS',
  cas: 'CAS',
  off: 'Off',
  on: 'On',
  boost: 'Boost',
  hardware: 'Hardware',
  native: 'Native / DLAA',
  quality: 'Quality',
  balanced: 'Balanced',
  performance: 'Performance',
  'ultra quality': 'Ultra Quality',
  'ultra performance': 'Ultra Performance',
  '2x': '2×',
  '3x': '3×',
  '4x': '4×',
  low: 'Low',
  medium: 'Medium',
  high: 'High',
  ultra: 'Ultra',
  full: 'Full',
}

const MAX_LOG_LINES = 8000
const app = document.querySelector<HTMLDivElement>('#app')!

/* Application State */
let boot: Bootstrap
let config: Config
let tab: Tab = 'Play'
let hardware: Hardware | undefined
let modsStatus: ModsStatus = { count: 0, disabledCount: 0, hasNighthawk: false, dir: '', entries: [], conflicts: [] }
let benchmarkHistory: BenchmarkHistory = { runs: [], delta: null, benchmarkCardText: '', portwatchMarkdown: '' }
let storageInfo: StorageInfo | null = null
let lastGood: LastGoodInfo = { available: false, savedAt: 0 }
let storageBusy = false
let streamingHealth: StreamingHealth | null = null
let healthBusy = false
let autoTuneResult: AutoTuneResult | null = null
let sessionTune: SessionTune | null = null
let sessionAnalysis: SessionAnalysis | null = null
let sessionBusy = false
let customBackdropDataUri: string | null = null
let values: Values = {}
let definitions = new Map<string, Definition>()
let process: ProcessStatus | undefined
let starting = false
let stopping = false
let runtimeBusy = false
let runtimeLoading = false
let runtimeProgress: RuntimeProgress | undefined
let updateInfo: UpdateInfo | undefined
let updateChecking = false
let updateInstalling = false
let updateProgress: UpdateProgress | undefined
let updateDismissed = false
let packages: Package[] = []
let runtimesChecked = false
let runtimeRequest = 0
let settingsRequest = 0
let configQueue: Promise<void> = Promise.resolve()
let settingsQueue: Promise<void> = Promise.resolve()
let pendingSettingWrites: Values = {}
let settingFlushTimer: number | undefined
let savingCount = 0
let saveFlashText = ''
let saveFlashTimer: number | undefined
let ready = false
let pathStates: Record<keyof Paths, PathCheckState> = {
  gameDir: { state: 'missing', detail: 'Checking…' },
  larpExe: { state: 'missing', detail: 'Checking…' },
  dataDir: { state: 'missing', detail: 'Checking…' },
  cacheDir: { state: 'missing', detail: 'Checking…' },
  bindings: { state: 'optional', detail: 'Optional' },
  shaderReplace: { state: 'optional', detail: 'Auto' },
}
type NoticeAction = { label: string; action: string; primary?: boolean }
let notice: { text: string; error: boolean; actions?: NoticeAction[] } | undefined
let crashReport: CrashReport | null = null
let crashReportCopied = false
let backdropSaveTimer: number | undefined
let logLines: StoredLogLine[] = []
let logFilter: LogFilter = 'all'
let autoScroll = true
let search = ''
let settingsTab: SettingsTab = 'graphics'
let untestedOpen = false
let paletteOpen = false
let tokensOpen = false
let colorSaveTimer: number | undefined
let copyFeedbackTimer: number | undefined
let bindingsState: Bindings | undefined
let bindingsPath = ''
let bindingsExists = false
let bindingsLoading = false
let bindingsError: string | undefined
let bindingsSaveTimer: number | undefined
let capturingBind: { action: string; index: number | null } | null = null
let lookKeysOpen = false

let telemetry: LiveTelemetry = { startedAt: null, fps: null, frameMs: null }
let shaderStats: ShaderStats = { translated: null, total: null, cached: null, pipelines: null }
let shaderPipelineSum = 0

/* ============================================================================
 * Utilities
 * ============================================================================ */

function el<T extends HTMLElement = HTMLElement>(id: string): T | null {
  return document.getElementById(id) as T | null
}

function esc(value: unknown): string {
  return String(value ?? '').replace(/[&<>"']/g, ch => ({
    '&': '&amp;',
    '<': '&lt;',
    '>': '&gt;',
    '"': '&quot;',
    "'": '&#39;',
  })[ch]!)
}

function tx(source: string, ...args: (string | number)[]): string {
  return esc(t(source, ...args))
}

function baseName(path: string): string {
  const clean = path.replace(/[\\/]+$/, '')
  return clean.split(/[\\/]/).pop() || clean
}

function formatBytes(bytes: number): string {
  if (bytes >= 1024 ** 3) return t('{0} GiB', (bytes / 1024 ** 3).toFixed(1).replace(/\.0$/, ''))
  if (bytes >= 1024 ** 2) return t('{0} MiB', (bytes / 1024 ** 2).toFixed(1).replace(/\.0$/, ''))
  if (bytes >= 1024) return t('{0} KiB', Math.round(bytes / 1024))
  return t('{0} B', bytes)
}

function formatDuration(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000))
  const hours = Math.floor(totalSec / 3600)
  const mins = Math.floor((totalSec % 3600) / 60)
  const secs = totalSec % 60
  const pad = (n: number) => String(n).padStart(2, '0')
  return hours > 0 ? `${pad(hours)}:${pad(mins)}:${pad(secs)}` : `${pad(mins)}:${pad(secs)}`
}

/** While the title is held for its first pipelines: the share made and,
 * once the game can tell, the time left; empty once they are all made. */
function heldProgress(p: ProcessStatus): string {
  if (p.done == null || p.total == null || p.total <= 0 || p.done >= p.total) return ''
  const pct = Math.round((p.done / p.total) * 100)
  const left = p.etaS != null ? ` · ${t('{0} left', formatDuration(p.etaS * 1000))}` : ''
  return t('Building pipelines {0}%', String(pct)) + left
}

function formatTimestamp(): string {
  const d = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
}

function compactGpuName(gpu: string | null | undefined): string {
  if (!gpu) return hardware ? t('No GPU reported') : t('Detecting…')
  return gpu
    .replace(/\bNVIDIA\s+GeForce\s+/i, '')
    .replace(/\bAMD\s+Radeon\s+/i, 'Radeon ')
    .replace(/\bIntel\(R\)\s+/i, 'Intel ')
    .replace(/\(TM\)|\(R\)/g, '')
    .replace(/\s+/g, ' ')
    .trim()
}

function isNvidiaGpu(): boolean {
  return !hardware?.gpu || /nvidia|geforce|rtx|gtx/i.test(hardware.gpu)
}

function isIntelGpu(): boolean {
  return Boolean(hardware?.gpu && /\bintel\b|\barc\b/i.test(hardware.gpu))
}

function frameGenerationOptions(): SegmentedOption[] {
  const gen = settingValue('frame_generator')
  const xessNonIntel = gen === 'xess' && !isIntelGpu()
  const fsrOnly2x = gen === 'fsr'
  if (!xessNonIntel && !fsrOnly2x) return segmentedTitleControls.frame_generation
  const reason = fsrOnly2x
    ? 'FSR Frame Generation supports 2× only.'
    : 'Intel XeSS Frame Generation runs at 2× on NVIDIA/AMD GPUs (3×/4× require Intel Arc).'
  return segmentedTitleControls.frame_generation.map(opt =>
    opt.value === '3x' || opt.value === '4x' ? { ...opt, disabled: true, title: reason } : opt,
  )
}

function larpRootDir(): string {
  return config.paths.larpExe.replace(/[\\/][^\\/]+$/, '')
}

function isBusyProcess(): boolean {
  return starting || !!process?.active
}

function settingValue(key: string): string {
  return pendingSettingWrites[key] ?? values[key] ?? 'default'
}

function isTitleModified(key: string): boolean {
  return settingValue(key) !== 'default'
}

function isLaunchModified(key: keyof LaunchOptions): boolean {
  return config.launch[key] !== boot.defaultLaunch[key]
}

function isFieldModified(key: string): boolean {
  if (key === 'resolution') return config.launch.resolution !== boot.defaultLaunch.resolution
  const def = definitions.get(key)
  if (def && !def.launchOnly) return isTitleModified(key)
  return isLaunchModified(key as keyof LaunchOptions)
}

function dlssFgStackState(): {
  checked: boolean
  dlssReady: boolean
  streamlineReady: boolean
  mfgReady: boolean
  missingIds: string[]
} {
  if (!runtimesChecked || packages.length === 0) {
    return { checked: false, dlssReady: false, streamlineReady: false, mfgReady: false, missingIds: [] }
  }
  const ok = (id: string) => {
    const p = packages.find(pkg => pkg.id === id)
    return !!p && p.status !== 'Missing'
  }
  const dlssReady = ok('dlss')
  const streamlineReady = ok('streamline')
  const mfgReady = ok('mfg')
  const missingIds: string[] = []
  if (!dlssReady) missingIds.push('dlss')
  if (!streamlineReady) missingIds.push('streamline')
  if (!mfgReady) missingIds.push('mfg')
  return { checked: true, dlssReady, streamlineReady, mfgReady, missingIds }
}

/** Contextual dimming rules inspired by Downhill Revived (`when` + `offHint`). */
function getFieldDimState(key: string): { disabled: boolean; offHint?: string } {
  const up = settingValue('upscaler')
  const fg = settingValue('frame_generation')
  const fgOff = fg === 'default' || fg === 'off'
  const gen = settingValue('frame_generator')

  if (key === 'upscaler_mode' || key === 'upscaler_sharpening') {
    if (up === 'off') return { disabled: true, offHint: t('Choose DLSS, FSR or XeSS to adjust this.') }
  }
  if (key === 'dlssPreset' || key === 'ray_reconstruction' || key === 'dlssInt8') {
    if (up === 'off' || up === 'fsr' || up === 'xess') {
      return { disabled: true, offHint: t('Only when Upscaler is set to DLSS or Auto.') }
    }
  }
  if (key === 'upscaler_sharpener') {
    if (up === 'off' || up === 'fsr' || up === 'xess') {
      return { disabled: true, offHint: t('Only when Upscaler is set to DLSS or Auto (FSR/XeSS handle sharpening).') }
    }
    const sharp = settingValue('upscaler_sharpening')
    if (sharp === 'off') {
      return { disabled: true, offHint: t('Only when Upscaler Sharpening is on.') }
    }
  }
  if (key === 'frame_generator') {
    if (fgOff) return { disabled: true, offHint: t('Turn on Frame Generation above to choose DLSS, FSR, or XeSS.') }
  }
  if (key === 'useMfgUnlocker') {
    if (fgOff) return { disabled: true, offHint: t('Turn on Frame Generation above to use MFG-Unlocker.') }
    if (gen === 'fsr' || gen === 'xess') return { disabled: true, offHint: t('Only used with DLSS Frame Generation.') }
  }
  return { disabled: false }
}

/* ============================================================================
 * Notices & Instant Auto-Save Persistence
 * ============================================================================ */

function setNotice(text?: unknown, error = false, actions?: NoticeAction[]): void {
  notice = text === undefined || text === '' ? undefined : { text: String(text), error, actions }
  renderNotice()
}

function refineFailureNotice(raw: string): { text: string; actions: NoticeAction[] } {
  // Refine the backend's diagnosis, never a code embedded in a panic or quoted game output.
  // In particular, 0xC0000409 alone says nothing about VRAM (#216).
  const isPagefileOom = /^Windows ran out of virtual memory \/ pagefile/i.test(raw)
  const gpuCode = /^GPU (?:failure|Driver Reset \/ Device Removed) \(0x(887a000[567])\)/i.exec(raw)?.[1]
  const isVramOom = /^Out of VRAM\b/i.test(raw)
  if (/internal (?:DAIRI|VODKA) error|0xc0000409/i.test(raw) && !isVramOom) {
    return { text: raw, actions: [{ label: 'Open Logs Folder', action: 'open-logs' }] }
  }
  const missingFixes = setupChecks.filter(isBulkSetupFix)
  const warnings = setupChecks.filter(c => (c.status === 'bad' || c.status === 'warn') && !c.fix)

  const actions: NoticeAction[] = []
  if (missingFixes.length > 0) {
    actions.push({ label: t('Apply missing fixes ({0})', missingFixes.length), action: 'setup-apply-all', primary: true })
    actions.push({ label: t('Open PC Setup'), action: 'notice-open-setup' })
  }

  if (isPagefileOom) {
    const pf = setupChecks.find(c => c.id === 'pagefile')
    if (pf?.fix) {
      return {
        text: t('Windows ran out of virtual memory (os error 1455). {0} Click below to set your pagefile to System Managed, then restart Windows.', backendText(pf.detail)),
        actions: [
          { label: 'Set Pagefile to System Managed', action: 'setup-pagefile', primary: true },
          { label: 'Open PC Setup', action: 'notice-open-setup' },
          { label: 'Open Logs Folder', action: 'open-logs' },
        ],
      }
    }
    const detail = pf?.status === 'warn'
      ? backendText(pf.detail)
      : t('Free up 20+ GB on your Windows drive (or add a pagefile on another SSD) and close browsers/heavy apps.')
    return {
      text: t('Windows ran out of virtual memory (os error 1455). Commit limit was exhausted. {0}', detail),
      actions: [
        { label: 'Open PC Setup', action: 'notice-open-setup' },
        { label: 'Open Logs Folder', action: 'open-logs' },
      ],
    }
  }

  if (gpuCode || isVramOom) {
    const prefix = gpuCode ? t('GPU failure (0x{0})', gpuCode.toUpperCase()) : t('Out of video memory')

    if (missingFixes.length > 0) {
      const names = missingFixes.map(c => t(c.title)).join(', ')
      return {
        text: t('{0}. Review these items in PC Setup and try again: {1}.', prefix, names),
        actions: [...actions, { label: t('Open Logs Folder'), action: 'open-logs' }],
      }
    }

    // All PC Setup fixes are already applied — only suggest settings not yet lowered.
    const tips: string[] = []
    const tex = String(settingValue('texture_detail') ?? 'default').toLowerCase()
    if (tex === 'default' || tex === 'full' || tex === '0') tips.push(t('lower Texture Detail (-1 or -2)'))
    const fg = String(settingValue('frame_generation') ?? 'off').toLowerCase()
    if (fg !== 'off' && fg !== 'default' && fg !== '0') tips.push(t('try Frame Generation Off'))
    const mode = String(settingValue('upscaler_mode') ?? '').toLowerCase()
    if (mode === 'native' || mode === 'ultra quality' || mode === 'quality') {
      tips.push(t('lower Upscaler Mode to Balanced or Performance'))
    }
    if (config.launch.console === 'series-x') {
      tips.push(t('try Series S profile to cut VRAM usage'))
    }
    if (warnings.length > 0) {
      tips.push(t('check {0} in PC Setup', warnings.map(w => t(w.title)).join(', ')))
    }
    tips.push(t('close browsers and overlays (Discord, GeForce Experience, RivaTuner)'))

    const nextStep = tips.length > 0 ? t('To reduce GPU memory pressure: {0}.', tips.join('; ')) : ''
    return {
      text: t('{0}. {1} If this continues, share your logs.', prefix, nextStep),
      actions: [
        { label: t('Open Graphics Settings'), action: 'notice-open-graphics', primary: true },
        { label: t('Open Logs Folder'), action: 'open-logs' },
      ],
    }
  }

  actions.push({ label: t('Open Logs Folder'), action: 'open-logs' })
  return { text: raw, actions }
}

function renderNotice(): void {
  const host = el('notice')
  if (!host) return
  if (!notice) {
    host.hidden = true
    return
  }
  host.hidden = false
  host.classList.toggle('error', notice.error)
  const actionsHtml = notice.actions?.length
    ? `<div class="notice-actions">${notice.actions
        .map(a => `<button type="button" class="btn sm${a.primary ? ' primary' : ''}" data-action="${esc(a.action)}"><span>${tx(a.label)}</span></button>`)
        .join('')}</div>`
    : ''
  host.innerHTML = `<div class="notice-body"><span>${esc(backendText(notice.text))}</span>${actionsHtml}</div>
    <button type="button" class="notice-close" data-action="dismiss-notice" aria-label="${tx('Dismiss notice')}">${icons.close}</button>`
}

function flashSaved(label: string): void {
  saveFlashText = label
  window.clearTimeout(saveFlashTimer)
  updateSyncPill()
  saveFlashTimer = window.setTimeout(() => {
    saveFlashText = ''
    updateSyncPill()
  }, 2400)
}

function updateSyncPill(): void {
  const pill = el('settings-sync-pill')
  if (!pill) return
  if (savingCount > 0) {
    pill.classList.add('is-busy')
    pill.innerHTML = `<span class="dot live"></span><span>${tx('Saving…')}</span>`
  } else if (saveFlashText) {
    pill.classList.remove('is-busy')
    pill.innerHTML = `<span class="dot ok"></span><span>${esc(saveFlashText)}</span>`
  } else {
    pill.classList.remove('is-busy')
    pill.innerHTML = `<span class="dot ok"></span><span>${tx('Auto-saved')}</span>`
  }
  pill.classList.toggle('is-flash', savingCount === 0 && !!saveFlashText)
  pill.title = t('Changes save automatically')
}

function saveConfig(flashLabel?: string): Promise<void> {
  const snapshot = structuredClone(config)
  savingCount++
  updateSyncPill()
  const write = configQueue.then(() => invoke<void>('save_config', { config: snapshot }))
  configQueue = write
    .then(() => {
      if (flashLabel) flashSaved(t('Saved · {0}', t(flashLabel)))
    })
    .catch(error => setNotice(error, true))
    .finally(() => {
      savingCount = Math.max(0, savingCount - 1)
      updateSyncPill()
    })
  return write
}

function flushSettingWrites(flashLabel?: string): Promise<void> {
  window.clearTimeout(settingFlushTimer)
  settingFlushTimer = undefined
  const batch = { ...pendingSettingWrites }
  const keys = Object.keys(batch)
  if (!keys.length) return settingsQueue
  pendingSettingWrites = {}

  if (!config.paths.dataDir) {
    setNotice(t('Configure Data Directory in Settings → Game & Paths to save settings.ini.'), true)
    return Promise.resolve()
  }

  savingCount++
  settingsRequest++
  updateSyncPill()
  const dataDir = config.paths.dataDir
  const write = settingsQueue.then(() => invoke<Values>('save_settings', { dataDir, changes: batch }))
  let failed = false
  settingsQueue = write
    .then(result => {
      values = result
      if (flashLabel) flashSaved(t('Saved · {0}', t(flashLabel)))
    })
    .catch(error => {
      failed = true
      setNotice(error, true)
    })
    .finally(() => {
      savingCount = Math.max(0, savingCount - 1)
      updateSyncPill()
      if (failed) void refreshSettings()
    })
  return settingsQueue
}

function saveTitleSetting(key: string, nextValue: string, label?: string, debounceMs = 0): void {
  if (nextValue === 'default') delete values[key]
  else values[key] = nextValue
  pendingSettingWrites[key] = nextValue

  // Clamp 3x/4x down to 2x when switching to a generator that caps this GPU at 2x.
  if (key === 'frame_generator' && (nextValue === 'fsr' || (nextValue === 'xess' && !isIntelGpu()))) {
    const fg = settingValue('frame_generation')
    if (fg === '3x' || fg === '4x') {
      values.frame_generation = '2x'
      pendingSettingWrites.frame_generation = '2x'
    }
  }

  const readable = label ?? definitions.get(key)?.label ?? key
  const valLabel = key === 'upscaler' && nextValue === 'off' ? t('Game Default (TAAU)')
    : nextValue === 'default' ? t('Auto') : formatChoiceLabel(nextValue)
  const flashMsg = `${t(readable)}: ${t(valLabel)}`

  if (debounceMs > 0) {
    window.clearTimeout(settingFlushTimer)
    settingFlushTimer = window.setTimeout(() => {
      void flushSettingWrites(flashMsg)
    }, debounceMs)
  } else {
    void flushSettingWrites(flashMsg)
  }
}

function scheduleColorSave(): void {
  window.clearTimeout(colorSaveTimer)
  colorSaveTimer = window.setTimeout(() => {
    void saveConfig().catch(() => undefined)
  }, 220)
}

/* ============================================================================
 * Live Process Log Parsing (FPS & Shader Prep Counters)
 * ============================================================================ */

function resetLiveMetrics(kind: ProcessKind): void {
  telemetry = { startedAt: Date.now(), fps: null, frameMs: null }
  if (kind === 'shaders') {
    shaderStats = { translated: null, total: null, cached: null, pipelines: null }
    shaderPipelineSum = 0
  }
}

function ingestLogMetrics(line: LogLine): void {
  const text = line.text
  if (process?.active && process.kind === 'play') {
    const fpsMatch = text.match(/\b(\d+(?:\.\d+)?)\s*fps(?:,\s*(\d+(?:\.\d+)?)\s*ms\/frame)?/i)
    if (fpsMatch) {
      const fps = Number.parseFloat(fpsMatch[1])
      if (Number.isFinite(fps)) telemetry.fps = fps
      if (fpsMatch[2]) {
        const ms = Number.parseFloat(fpsMatch[2])
        if (Number.isFinite(ms)) telemetry.frameMs = ms
      }
      updateHeroLiveReadout()
      updateTopbarLiveChip()
    }
  }

  if (process?.active && process.kind === 'shaders') {
    let changed = false
    const prog = text.match(/PROGRESS\s+(\d+)\/(\d+)/i)
    if (prog) {
      shaderStats.translated = Number.parseInt(prog[1], 10)
      shaderStats.total = Number.parseInt(prog[2], 10)
      changed = true
    }
    const progs = text.match(/programs\s+(\d+)\s+translated\s+of\s+(\d+)/i)
    if (progs) {
      shaderStats.translated = Number.parseInt(progs[1], 10)
      shaderStats.total = Number.parseInt(progs[2], 10)
      changed = true
    }
    const cachedKv = text.match(/(?:cached|cache\s*hits?)[=:\s]+(\d+)/i)
    if (cachedKv) {
      shaderStats.cached = Number.parseInt(cachedKv[1], 10)
      changed = true
    } else {
      const dups = text.match(/containers\s+\d+\s+\((\d+)\s+duplicates?\s+skipped\)/i)
      if (dups) {
        shaderStats.cached = Number.parseInt(dups[1], 10)
        changed = true
      }
    }
    const pipeKv = text.match(/pipelines[=:\s]+(\d+)/i)
    if (pipeKv) {
      shaderStats.pipelines = Number.parseInt(pipeKv[1], 10)
      changed = true
    } else {
      const dxilPipe = text.match(/(\d+)\s+pipelines\b/i)
      if (dxilPipe) {
        shaderPipelineSum += Number.parseInt(dxilPipe[1], 10)
        shaderStats.pipelines = shaderPipelineSum
        changed = true
      }
    }
    if (changed) updateShaderDrawer()
  }
}

/* ============================================================================
 * Chrome, Navigation & Live Indicator Updates
 * ============================================================================ */

function getPageTitleHtml(): string {
  if (tab === 'Setup') return esc(t('PC Setup'))
  if (tab !== 'Play') return esc(t(tab))
  if (process?.active && process.kind === 'play') return tx('Playing')
  if (process?.active && process.kind === 'shaders') return esc(t('Prepare Shaders'))
  if (!ready) return tx('Set up DAIRI')
  return esc(t('Ready to play'))
}

function getTopbarSubtitle(): string {
  switch (tab) {
    case 'Play':
      return ready
        ? t('Changes save automatically')
        : t('Select the game folder and dairi.exe.')
    case 'Setup':
      return t('Check your PC for common problems.')
    case 'Settings':
      return t('Saves automatically. Restart the game to apply changes.')
    case 'Mods':
      return modsStatus.count > 0 || modsStatus.disabledCount > 0
        ? t('{0} active · {1} disabled', modsStatus.count, modsStatus.disabledCount)
        : t('Manage .dll and .asi mods in your mods folder')
    case 'Runtimes': {
      const verified = packages.filter(p => p.status === 'Verified').length
      return runtimesChecked
        ? t('{0} / {1} verified · SHA-256', verified, packages.length)
        : t('Signed runtimes & MFG-Unlocker')
    }
    case 'Console':
      return t('{0} lines captured', logLines.length.toLocaleString(getLanguage()))
  }
}

function updateTopbarLiveChip(): void {
  const chip = el('topbar-live-chip')
  if (!chip) return
  if (process?.active) {
    chip.hidden = false
    const label = el('topbar-live-label')
    if (label) {
      if (process.kind === 'play' && heldProgress(process)) {
        label.textContent = heldProgress(process)
      } else if (process.kind === 'play') {
        const elapsed = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
        const fpsPart = telemetry.fps != null ? ` · ${telemetry.fps.toFixed(0)} FPS` : ''
        label.textContent = t('Running {0}{1}', elapsed, fpsPart)
      } else if (process.kind === 'shaders') {
        const pct =
          process.done != null && process.total != null && process.total > 0
            ? ` ${Math.round((Math.min(process.done, process.total) / process.total) * 100)}%`
            : ''
        label.textContent = t('Shaders{0}', pct)
      } else {
        label.textContent = t('NV Profile…')
      }
    }
  } else if (runtimeBusy) {
    chip.hidden = false
    const label = el('topbar-live-label')
    if (label) label.textContent = runtimeProgress?.message ? t('Installing · {0}', backendText(runtimeProgress.message)) : t('Installing runtimes…')
  } else {
    chip.hidden = true
  }
}

function updatePaletteTrigger(): void {
  const active = detectActivePreset(config.theme)
  const custom = hasCustomTokenOverrides(config.theme)
  const preset = getPreset(active)
  const resolved = resolveEffectiveTokens(config.theme)
  const nameEl = el('palette-trigger-name')
  const swatchesEl = el('palette-trigger-swatches')
  if (nameEl) nameEl.textContent = custom ? t('{0} (Custom)', t(preset.name)) : t(preset.name)
  if (swatchesEl) {
    swatchesEl.innerHTML = [resolved.bg, resolved.surface, resolved.accent]
      .map(c => `<span class="swatch-dot" style="background:${c}"></span>`)
      .join('')
  }
  for (const btn of document.querySelectorAll<HTMLButtonElement>('.theme-chip[data-preset]')) {
    btn.setAttribute('aria-pressed', String(btn.dataset.preset === active && !custom))
  }
}

function activeNavId(): NavId {
  if (tab === 'Settings') {
    if (settingsTab === 'graphics' || settingsTab === 'upscaling') return 'Graphics'
    if (settingsTab === 'keybinds') return 'Controls'
    return 'Settings'
  }
  return tab
}

function vramTierLabel(): string {
  const gb = (hardware?.vramBytes ?? 0) / 2 ** 30
  if (gb <= 0) return ''
  if (gb < 9.5) return t('6–8 GB')
  if (gb < 13.5) return t('12 GB')
  return t('16 GB+ Ultra')
}

function isMeshResidentActive(): boolean {
  const mode = config.launch.keepMeshPipelines
  if (mode === 'on') return true
  if (mode === 'off') return false
  const ramGb = (hardware?.totalRamBytes ?? 0) / 2 ** 30
  return ramGb >= 30
}

function updateChrome(): void {
  const currentNav = activeNavId()
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-nav-tab]')) {
    const selected = btn.dataset.navTab === currentNav
    btn.setAttribute('aria-selected', String(selected))
    btn.tabIndex = selected ? 0 : -1
  }

  const nighthawkPill = el('nav-nighthawk-pill')
  if (nighthawkPill) {
    nighthawkPill.hidden = modsStatus.count === 0
    nighthawkPill.title = modsStatus.dir
      ? `${modsStatus.dir} (${modsStatus.count})`
      : t('Mods: {0} loaded', modsStatus.count)
  }

  const gpuPill = el('nav-gpu-pill')
  if (gpuPill) {
    const gpuShort = compactGpuName(hardware?.gpu)
    const vram = hardware?.vramBytes != null ? formatBytes(hardware.vramBytes) : ''
    gpuPill.textContent = vram ? `${gpuShort} · ${vram}` : gpuShort
    gpuPill.title = hardware?.gpu ?? ''
  }

  const pageHead = el('page-head')
  if (pageHead) {
    pageHead.hidden = tab === 'Play' && ready
  }

  const runtimesBadge = el('nav-badge-runtimes')
  if (runtimesBadge) {
    const missing = packages.filter(p => p.status !== 'Verified').length
    if (!runtimesChecked || packages.length === 0 || missing === 0) {
      runtimesBadge.hidden = true
    } else {
      runtimesBadge.hidden = false
      runtimesBadge.textContent = String(missing)
    }
  }

  const consoleDot = el('nav-dot-console')
  if (consoleDot) consoleDot.hidden = !process?.active

  const statusDot = el('rail-status-dot')
  const statusText = el('rail-status-text')
  if (statusDot && statusText) {
    statusDot.className = 'dot'
    if (stopping) {
      statusDot.classList.add('warn')
      statusText.textContent = t('Stopping…')
    } else if (process?.active) {
      statusDot.classList.add('live')
      if (process.kind === 'play' && heldProgress(process)) {
        statusText.textContent = heldProgress(process)
      } else if (process.kind === 'play') {
        const elapsed = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
        statusText.textContent = t('Running · {0}', elapsed)
      } else if (process.kind === 'shaders') {
        const pct =
          process.done != null && process.total != null && process.total > 0
            ? ` · ${Math.round((Math.min(process.done, process.total) / process.total) * 100)}%`
            : ''
        statusText.textContent = t('Shaders{0}', pct)
      } else {
        statusText.textContent = t('NV Profile…')
      }
    } else if (starting) {
      statusDot.classList.add('live')
      statusText.textContent = t('Starting…')
    } else if (updateInstalling) {
      statusDot.classList.add('live')
      statusText.textContent = t('Updating…')
    } else if (runtimeBusy) {
      statusDot.classList.add('live')
      statusText.textContent = t('Installing…')
    } else if (process?.failed) {
      statusDot.classList.add('danger')
      statusText.textContent = t('Last run failed')
    } else if (ready) {
      statusDot.classList.add('ok')
      statusText.textContent = t('Ready to play')
    } else {
      statusDot.classList.add('warn')
      statusText.textContent = t('Setup required')
    }
  }

  const titleEl = el('topbar-title')
  const metaEl = el('topbar-meta')
  if (titleEl) titleEl.innerHTML = getPageTitleHtml()
  if (metaEl) metaEl.textContent = getTopbarSubtitle()
  updateTopbarLiveChip()
  updatePaletteTrigger()

  const quickLaunch = el<HTMLButtonElement>('topbar-launch')
  if (quickLaunch) {
    const isRunning = !!process?.active
    const label = isRunning
      ? stopping
        ? process?.kind === 'play' ? t('Stopping…') : t('Canceling…')
        : process?.kind === 'play' ? t('Stop') : t('Cancel')
      : starting
        ? t('Starting…')
        : t('Play')
    quickLaunch.innerHTML = `${isRunning ? icons.stop : icons.play}<span>${esc(label)}</span>`
    quickLaunch.classList.toggle('is-running', isRunning)
    quickLaunch.disabled = stopping || starting || runtimeBusy || updateInstalling || (!isRunning && !ready)
    quickLaunch.title = !isRunning && !ready ? t('Finish setup on the Play page first') : ''
  }

  const heroLaunch = el<HTMLButtonElement>('hero-launch-btn')
  if (heroLaunch) {
    const isRunning = !!process?.active
    const label = isRunning
      ? stopping
        ? process?.kind === 'play' ? t('Stopping…') : t('Canceling…')
        : process?.kind === 'play' ? t('Stop') : t('Cancel')
      : starting
        ? t('Starting…')
        : t('LAUNCH DAIRI')
    heroLaunch.innerHTML = `${isRunning ? icons.stop : icons.play}<span>${esc(label)}</span>`
    heroLaunch.classList.toggle('is-running', isRunning)
    heroLaunch.disabled = stopping || starting || runtimeBusy || updateInstalling || (!isRunning && !ready)
  }

  updateHeroButtons()
  updateShaderDrawer()
  updateSyncPill()
  drawUpdateUi()

  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-process]')) {
    btn.disabled = isBusyProcess() || runtimeBusy || updateInstalling || !config.paths.larpExe
  }
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-runtime]')) {
    btn.disabled = isBusyProcess() || runtimeBusy || updateInstalling || btn.dataset.unavailable === 'true'
  }
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-action="install-dlss-fg"]')) {
    btn.disabled = isBusyProcess() || runtimeBusy || updateInstalling || !config.paths.larpExe
  }
}

/* ============================================================================
 * Shared Control Renderers (Clean Flat Hairline Rows)
 * ============================================================================ */

function formatChoiceLabel(value: string): string {
  if (TITLE_CASE[value]) return t(TITLE_CASE[value])
  if (/^\d+x\d+$/.test(value)) return value.replace('x', '×')
  return t(value.charAt(0).toUpperCase() + value.slice(1))
}

function renderSegmentedHtml(
  kind: 'setting' | 'option',
  key: string,
  current: string,
  options: SegmentedOption[],
  disabled = false,
): string {
  const label = kind === 'setting' ? definitions.get(key)?.label : launchFields.find(f => f.key === key)?.label
  return `<div class="segmented" role="radiogroup" aria-label="${tx(label ?? key)}">${options
    .map(opt => {
      const pressed = opt.matches ? opt.matches.includes(current) : current === opt.value
      const isDisabled = disabled || Boolean(opt.disabled)
      const titleAttr = opt.title ? ` title="${tx(opt.title)}"` : ''
      return `<button type="button" class="seg-btn" data-seg-kind="${kind}" data-seg-key="${esc(key)}" data-seg-value="${esc(opt.value)}" aria-pressed="${pressed}"${titleAttr}${isDisabled ? ' disabled' : ''}>${esc(t(opt.label))}</button>`
    })
    .join('')}</div>`
}

function formatSliderReadout(
  key: string,
  val: string,
): { text: string; isDefault: boolean; index: number; min: number; max: number; pct: number } {
  if (key === 'upscaler_sharpening') {
    const steps = ['off', '0.1', '0.2', '0.3', '0.4', '0.5', '0.6', '0.7', '0.8', '0.9', '1']
    if (val === 'default') return { text: t('Auto (0.2)'), isDefault: true, index: 2, min: 0, max: 10, pct: 20 }
    if (val === 'off') return { text: t('Off'), isDefault: false, index: 0, min: 0, max: 10, pct: 0 }
    const idx = Math.max(0, steps.indexOf(val))
    const numeric = Number.parseFloat(val)
    return {
      text: Number.isFinite(numeric) ? numeric.toFixed(1) : val,
      isDefault: false,
      index: idx,
      min: 0,
      max: 10,
      pct: (idx / 10) * 100,
    }
  }
  if (val === 'default') {
    return { text: t('Auto (2.40)'), isDefault: true, index: 15, min: 0, max: 30, pct: 50 }
  }
  const num = Number.parseInt(val, 10)
  const clamped = Number.isFinite(num) ? Math.min(30, Math.max(0, num)) : 15
  const gammaVal = (clamped * 0.0533 + 1.6).toFixed(2)
  return {
    text: `${clamped} · ${gammaVal}γ`,
    isDefault: false,
    index: clamped,
    min: 0,
    max: 30,
    pct: (clamped / 30) * 100,
  }
}

function defaultResolutionLabel(): string {
  return isSeriesS()
    ? t('Default ({0} · {1})', '1920×1080', 'Series S')
    : t('Default ({0} · {1})', '3840×2160', 'Series X')
}

function renderResolutionSelectHtml(id: string): string {
  const resDef = definitions.get('resolution')
  const choices = resDef?.choices ?? ['1280x720', '1600x900', '1920x1080', '2560x1440', '3840x2160']
  const current = config.launch.resolution
  const opts: [string, string][] = [
    ['default', defaultResolutionLabel()],
    ...choices.map(c => [c, formatChoiceLabel(c)] as [string, string]),
  ]
  return `
    <div class="select-wrap">
      <select id="${id}" class="select-native" data-option="resolution">
        ${opts.map(([v, l]) => `<option value="${esc(v)}"${current === v ? ' selected' : ''}>${tx(l)}</option>`).join('')}
      </select>
      <span class="select-chevron">${icons.chevron}</span>
    </div>`
}

function isSeriesS(): boolean {
  return config.launch.console === 'series-s'
}

function nativeAvailable(): boolean {
  return allowsNative(config.launch.console, config.launch.resolution, settingValue('upscaler'), isNvidiaGpu())
}

// Keep a saved Native preference when changing profile or resolution. Display
// the effective fallback without silently overwriting the player's INI.
function displayChoice(key: string): string {
  const value = settingValue(key)
  return key === 'upscaler_mode' && value === 'native' && !nativeAvailable() ? 'quality' : value
}

function choicesFor(key: string, choices: string[]): string[] {
  return key === 'upscaler_mode' && !nativeAvailable() ? choices.filter(c => c !== 'native') : choices
}

function renderUpscalerModeSelectHtml(id: string, disabled = false): string {
  const def = definitions.get('upscaler_mode')
  const choices = choicesFor('upscaler_mode', def?.choices ?? ['native', 'ultra quality', 'quality', 'balanced', 'performance', 'ultra performance'])
  const current = displayChoice('upscaler_mode')
  const { console: profile, resolution } = config.launch
  const backend = settingValue('upscaler')
  const opts = ['default', ...choices].map(mode => {
    const label = mode === 'default' ? t('Auto') : formatChoiceLabel(mode)
    const size = renderDimensions(profile, resolution, mode, backend, isNvidiaGpu())
    return [mode, size ? `${label} · \u2066${size}\u2069` : label]
  })
  return `
    <div class="select-wrap">
      <select id="${id}" class="select-native" data-setting="upscaler_mode"${disabled ? ' disabled' : ''}>
        ${opts.map(([v, l]) => `<option value="${esc(v)}"${current === v ? ' selected' : ''}>${esc(l)}</option>`).join('')}
      </select>
      <span class="select-chevron">${icons.chevron}</span>
    </div>`
}

/* ============================================================================
 * PLAY VIEW (First-Run 2-Step Setup OR Ready Quick-Launch + Quick Graphics)
 * ============================================================================ */

// The Play/Stop button lives in the footer (updateChrome); the Play page only shows live stats.
function updateHeroButtons(): void {
  updateHeroLiveReadout()
}

function updateHeroLiveReadout(): void {
  const box = el('hero-telemetry')
  if (!box) return
  const show = !!process?.active && process.kind === 'play'
  box.hidden = !show
  if (!show) return

  const elapsedEl = el('telemetry-elapsed')
  const fpsEl = el('telemetry-fps')
  const msEl = el('telemetry-ms')
  if (elapsedEl) {
    elapsedEl.textContent = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
  }
  if (fpsEl) {
    fpsEl.innerHTML = telemetry.fps != null ? `${telemetry.fps.toFixed(1)}<small>FPS</small>` : '—'
  }
  if (msEl) {
    msEl.innerHTML = telemetry.frameMs != null ? `${telemetry.frameMs.toFixed(1)}<small>${tx('ms')}</small>` : '—'
  }
}

function updateShaderDrawer(): void {
  const drawer = el('shader-drawer')
  if (!drawer) return
  const show = !!process?.active && process.kind === 'shaders'
  drawer.hidden = !show
  if (!show || !process) return

  const msgEl = el('shader-msg')
  const pctEl = el('shader-pct')
  const track = el('shader-track')
  const fill = el('shader-fill')
  const cTrans = el('shader-c-translated')
  const cCached = el('shader-c-cached')
  const cPipes = el('shader-c-pipelines')
  const cElapsed = el('shader-c-elapsed')
  const cancelBtn = el<HTMLButtonElement>('shader-cancel')

  const done = process.done ?? shaderStats.translated
  const total = process.total ?? shaderStats.total
  const hasDeterminate = done != null && total != null && total > 0
  const pct = hasDeterminate ? Math.min(100, Math.round((Math.min(done, total) / total) * 100)) : null

  if (msgEl) {
    if (hasDeterminate) {
      msgEl.textContent = t('Translating shaders · {0} / {1}', done.toLocaleString(getLanguage()), total.toLocaleString(getLanguage()))
    } else if (!process.message || /^preparing shaders$/i.test(process.message.trim()) || /^starting/i.test(process.message.trim())) {
      msgEl.textContent = t('Scanning game shader archives (~1–2 min on first pass)…')
    } else {
      msgEl.textContent = backendText(process.message)
    }
  }
  if (cancelBtn) cancelBtn.disabled = stopping

  if (pctEl) pctEl.textContent = pct != null ? `${pct}%` : '…'
  if (track && fill) {
    track.classList.toggle('indeterminate', !hasDeterminate)
    fill.style.width = pct != null ? `${pct}%` : '34%'
  }

  if (cTrans) {
    cTrans.textContent =
      done != null && total != null ? `${done.toLocaleString(getLanguage())} / ${total.toLocaleString(getLanguage())}` : done != null ? done.toLocaleString(getLanguage()) : '—'
  }
  if (cCached) cCached.textContent = shaderStats.cached != null ? shaderStats.cached.toLocaleString(getLanguage()) : '—'
  if (cPipes) cPipes.textContent = shaderStats.pipelines != null ? shaderStats.pipelines.toLocaleString(getLanguage()) : '—'
  if (cElapsed) {
    cElapsed.textContent = telemetry.startedAt ? formatDuration(Date.now() - telemetry.startedAt) : '00:00'
  }
}

function renderFirstRunSetup(): string {
  const step1Done = pathStates.gameDir.state === 'ok'
  const step2Done = pathStates.larpExe.state === 'ok'
  const extraIssue =
    pathStates.dataDir.state !== 'ok'
      ? t('Data directory: {0}', backendText(pathStates.dataDir.detail))
      : pathStates.cacheDir.state !== 'ok'
        ? t('Cache directory: {0}', backendText(pathStates.cacheDir.detail))
        : ''

  return `
    <section class="onboarding-card" aria-label="${tx('First-time setup')}">
      <ol class="setup-steps">
        <li class="setup-step ${step1Done ? 'done' : 'now'}">
          <span class="step-num">${step1Done ? icons.check : '1'}</span>
          <div class="step-copy">
            <strong>${tx('Choose your game folder')}</strong>
            <small class="${pathStates.gameDir.state === 'error' ? 'bad' : ''}">${esc(
              step1Done ? config.paths.gameDir : pathStates.gameDir.state === 'error' ? backendText(pathStates.gameDir.detail) : t('Folder containing game_scarlett_master.exe'),
            )}</small>
          </div>
          <button type="button" class="btn ${step1Done ? 'sm' : 'primary sm'}" data-pick="gameDir">
            ${icons.folder}<span>${step1Done ? t('Change') : t('Choose Folder')}</span>
          </button>
        </li>
        <li class="setup-step ${step2Done ? 'done' : step1Done ? 'now' : ''}">
          <span class="step-num">${step2Done ? icons.check : '2'}</span>
          <div class="step-copy">
            <strong>${tx('Locate dairi.exe')}</strong>
            <small class="${pathStates.larpExe.state === 'error' ? 'bad' : ''}">${esc(
              step2Done ? config.paths.larpExe : pathStates.larpExe.state === 'error' ? backendText(pathStates.larpExe.detail) : t('Found automatically when placed beside the launcher'),
            )}</small>
          </div>
          <button type="button" class="btn ${step2Done ? 'sm' : step1Done ? 'primary sm' : 'sm'}" data-pick="larpExe">
            ${icons.folder}<span>${step2Done ? t('Change') : t('Browse')}</span>
          </button>
        </li>
      </ol>
      ${
        extraIssue
          ? `<div class="setup-extra-issue">
              <span class="dot warn"></span>
              <span>${esc(extraIssue)}</span>
              <button type="button" class="link-btn" data-jump-settings="game">${tx('Fix in Game & Paths')}</button>
            </div>`
          : ''
      }
    </section>`
}

function renderMfgBannerOnPlay(): string {
  if (!isNvidiaGpu()) return ''
  if (hardware?.nativeMfg) {
    return `
      <div class="mfg-inline-bar is-native">
        <div class="mfg-inline-info">
          <span class="dot ok"></span>
          <span>
            <strong>${tx('Blackwell Native MFG')}</strong>
            <span class="mfg-inline-sub">${tx('Native Streamline DLSS 4 Multi-Frame Generation active (MFGUnlocker automatically skipped).')}</span>
          </span>
        </div>
      </div>`
  }
  const stack = dlssFgStackState()
  const fgVal = settingValue('frame_generation')
  const fgActive = fgVal !== 'default' && fgVal !== 'off'
  const genVal = settingValue('frame_generator')
  const usingDlssFg = fgActive && genVal !== 'fsr' && genVal !== 'xess'

  if (!stack.checked) return ''

  if (stack.streamlineReady && stack.mfgReady) {
    const enabled = config.launch.useMfgUnlocker
    return `
      <div class="mfg-inline-bar">
        <div class="mfg-inline-info">
          <span class="dot ${enabled ? 'ok' : 'hollow'}"></span>
          <span>
            <strong>MFG-Unlocker v1.7.3</strong>
            <span class="mfg-inline-sub">${
              enabled
                ? usingDlssFg
                  ? t('Active · DLSS Frame Gen unlocked for RTX 20/30/40')
                  : t('Ready · unlocks DLSS Frame Gen (2×–4×) on RTX 20/30/40')
                : t('Installed but turned off')
            }</span>
          </span>
        </div>
        <div class="mfg-inline-actions">
          ${
            !usingDlssFg
              ? `<button type="button" class="btn sm" data-action="apply-best-preset">${tx('Enable DLSS FG 2×')}</button>`
              : ''
          }
          <label class="switch" title="${tx('Toggle built-in MFG-Unlocker')}">
            <input type="checkbox" data-option="useMfgUnlocker"${enabled ? ' checked' : ''}>
            <span class="switch-track"></span>
          </label>
        </div>
      </div>`
  }

  return `
    <div class="mfg-inline-bar is-missing">
      <div class="mfg-inline-info">
        <span class="dot warn"></span>
        <span>
          <strong>${tx('Unlock Native DLSS Frame Generation')}</strong>
          <span class="mfg-inline-sub">${tx('Install Streamline + built-in MFG-Unlocker (RTX 20/30/40) — much cleaner than FSR FG.')}</span>
        </span>
      </div>
      <div class="mfg-inline-actions">
        <button type="button" class="btn sm primary" data-action="install-dlss-fg">
          ${icons.download}<span>${tx('Install & Unlock')}</span>
        </button>
      </div>
    </div>`
}

function renderXessBannerOnPlay(): string {
  if (!runtimesChecked) return ''
  const up = settingValue('upscaler')
  const fg = settingValue('frame_generation')
  const fgActive = fg !== 'default' && fg !== 'off'
  const gen = settingValue('frame_generator')
  const wantsXess = up === 'xess' || (fgActive && gen === 'xess')
  if (!wantsXess) return ''
  const missing = packages.some(pkg => pkg.id === 'xess' && pkg.status === 'Missing')
  if (!missing) return ''
  const unavailable = !config.paths.larpExe
  const disabled = unavailable || runtimeBusy || isBusyProcess() || updateInstalling
  return `
    <div class="mfg-inline-bar is-missing">
      <div class="mfg-inline-info">
        <span class="dot warn"></span>
        <span>
          <strong>${tx('Intel XeSS 3.0.2 Runtime Required')}</strong>
          <span class="mfg-inline-sub">${tx('Download verified Intel XeSS SR + Frame Gen + XeLL DLLs in one click.')}</span>
        </span>
      </div>
      <div class="mfg-inline-actions">
        <button type="button" class="btn sm primary" data-runtime="xess" data-unavailable="${unavailable}"${disabled ? ' disabled' : ''}>
          ${icons.download}<span>${tx('Install XeSS')}</span>
        </button>
      </div>
    </div>`
}

function renderQuickGraphicsInner(): string {
  const up = settingValue('upscaler')
  const fg = settingValue('frame_generation')
  const fgOff = fg === 'default' || fg === 'off'
  const gen = settingValue('frame_generator')
  const scaleVal = config.launch.customUpscalerScale
  const meshMode = config.launch.keepMeshPipelines

  const row = (label: string, hint: string, control: string): string => `
      <div class="glass-row">
        <div class="glass-row-copy">
          <span class="quick-label">${label}</span>
          <small class="quick-hint">${hint}</small>
        </div>
        <div class="glass-row-ctrl">${control}</div>
      </div>`

  const modsBadge = modsStatus.count > 0
    ? `<span class="hero-chip is-accent"><span class="dot ok"></span><span>${tx('NightHAWK READY')} · ${tx('Mods: {0} loaded', modsStatus.count)}</span></span>`
    : `<span class="hero-chip"><span class="dot hollow"></span><span>${tx('No mods detected')}</span></span>`

  return `
    <div class="hero-cards-grid">
      <article class="glass-card" aria-label="${tx('Hardware Presets')}">
        <div class="glass-card-head">
          <h2 class="glass-card-title">${tx('Hardware Presets')}</h2>
          <span class="glass-card-badge">${esc(vramTierLabel() || 'RTX')}</span>
        </div>
        <div class="hw-preset-bar" role="group" aria-label="${tx('Hardware Presets')}">
          <button type="button" class="hw-preset-btn" data-hw-preset="tier-8gb">
            <strong>${tx('6–8 GB')}</strong>
            <small>Series S · ${tx('Balanced')}</small>
          </button>
          <button type="button" class="hw-preset-btn" data-hw-preset="tier-12gb">
            <strong>${tx('12 GB')}</strong>
            <small>Series S · ${tx('Quality')}</small>
          </button>
          <button type="button" class="hw-preset-btn" data-hw-preset="tier-16gb">
            <strong>${tx('16 GB+ Ultra')}</strong>
            <small>Series X · ${tx('Ultra')}</small>
          </button>
        </div>
        <div class="glass-rows">
          ${row(
            t('Console profile'),
            t('Series S uses less video memory. Series X shows more detail.'),
            renderSegmentedHtml('option', 'console', config.launch.console, [
              { value: 'series-s', label: 'Series S' },
              { value: 'series-x', label: 'Series X' },
            ]),
          )}
          ${row(t('Resolution'), t('Size of the game window.'), renderResolutionSelectHtml('quick-resolution'))}
        </div>
      </article>

      <article class="glass-card" aria-label="${tx('Upscaling & Frame Gen')}">
        <div class="glass-card-head">
          <h2 class="glass-card-title">${tx('Upscaling & Frame Gen')}</h2>
          <button type="button" class="link-btn" data-jump-settings="upscaling">
            <span>${tx('All settings')}</span>${icons.arrowRight}
          </button>
        </div>
        <div class="glass-rows">
          ${row(
            t('Upscaler'),
            displayChoice('upscaler_mode') !== settingValue('upscaler_mode') && up !== 'off'
              ? t('DLAA is unavailable with these settings. Using Quality.')
              : t('Boosts FPS by rendering fewer pixels.'),
            renderSegmentedHtml('setting', 'upscaler', up, segmentedTitleControls.upscaler) +
              renderUpscalerModeSelectHtml('quick-upscaler-mode', up === 'off'),
          )}
          ${row(
            t('Custom Upscaler Scale'),
            t('Override internal render scale (33–100%).'),
            `<div class="num-wrap has-unit">
              <input id="quick-custom-scale" class="input" type="number" data-option="customUpscalerScale"
                min="33" max="100" step="1" value="${scaleVal == null ? '' : esc(scaleVal)}" placeholder="${tx('Auto')}">
              <span class="num-unit">%</span>
            </div>`,
          )}
          ${row(
            t('Frame generation'),
            !fgOff && gen === 'xess' && !isIntelGpu()
              ? t('Intel XeSS runs at 2× on NVIDIA/AMD (3×/4× require Intel Arc).')
              : !fgOff && gen === 'fsr'
                ? t('AMD FSR inserts 1 generated frame (2×) on any GPU.')
                : t('Adds extra frames for smoother motion.'),
            renderSegmentedHtml('setting', 'frame_generation', fg, frameGenerationOptions()) +
              renderSegmentedHtml('setting', 'frame_generator', gen, segmentedTitleControls.frame_generator, fgOff),
          )}
          ${row(
            t('Frame generation floor'),
            t('Pauses frame generation while the game runs under this frame rate; it resumes 15% above it.'),
            renderSegmentedHtml(
              'setting',
              'frame_generation_min_base_fps',
              settingValue('frame_generation_min_base_fps'),
              segmentedTitleControls.frame_generation_min_base_fps,
              fgOff,
            ),
          )}
          ${row(
            t('FPS cap'),
            t('Highest frame rate the game runs at.'),
            renderSegmentedHtml('setting', 'frame_rate', settingValue('frame_rate'), segmentedTitleControls.frame_rate),
          )}
          ${row(
            t('Match what the PC holds'),
            t(friendlyDescriptions.frame_rate_match),
            renderSegmentedHtml('setting', 'frame_rate_match', settingValue('frame_rate_match'), segmentedTitleControls.frame_rate_match),
          )}
          ${row(
            t('Image boost when the card is idle'),
            t(friendlyDescriptions.image_boost),
            renderSegmentedHtml('setting', 'image_boost', settingValue('image_boost'), segmentedTitleControls.image_boost),
          )}
        </div>
      </article>

      <article class="glass-card" aria-label="${tx('Mesh Residency & HUD')}">
        <div class="glass-card-head">
          <h2 class="glass-card-title">${tx('Mesh Residency & HUD')}</h2>
          <button type="button" class="link-btn" data-jump-settings="graphics">
            <span>${tx('Graphics')}</span>${icons.arrowRight}
          </button>
        </div>
        <div class="glass-rows">
          ${row(
            t('Mesh Pipeline Residency'),
            t('Eliminates in-play material stutters (Auto enables on 32 GB+ RAM).'),
            renderSegmentedHtml('option', 'keepMeshPipelines', meshMode, [
              { value: 'auto', label: 'Auto' },
              { value: 'on', label: 'On' },
              { value: 'off', label: 'Off' },
            ]),
          )}
          ${row(
            t('Performance Overlay'),
            t('Press F9 to show FPS, frame time and video memory use.'),
            `<label class="switch">
              <input type="checkbox" data-option="perfOverlay"${config.launch.perfOverlay ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>`,
          )}
          ${row(
            t('Hide compilation progress'),
            t('Hides the progress bar. Compilation continues in the background.'),
            `<label class="switch">
              <input type="checkbox" data-option="hidePipelineBanner"${config.launch.hidePipelineBanner ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>`,
          )}
        </div>
      </article>

      <article class="glass-card" aria-label="${tx('DualSense & Controls')}">
        <div class="glass-card-head">
          <h2 class="glass-card-title">${tx('DualSense & Controls')}</h2>
          <button type="button" class="link-btn" data-jump-settings="keybinds">
            <span>${tx('Configure Controls')}</span>${icons.arrowRight}
          </button>
        </div>
        <div class="glass-rows">
          ${row(
            t('DualSense Adaptive Triggers'),
            t('Feel resistance in the L2 and R2 triggers.'),
            `<label class="switch">
              <input type="checkbox" data-option="dsTriggers"${config.launch.dsTriggers ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>`,
          )}
          ${row(
            t('DualSense Haptics'),
            t('5.1/7.1 surround-safe controller vibration and audio haptics.'),
            `<label class="switch">
              <input type="checkbox" data-option="dsHaptics"${config.launch.dsHaptics ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>`,
          )}
          <div class="glass-row">
            <div class="glass-row-copy">
              <span class="quick-label">${tx('Mods & Trainer Interop')}</span>
              <small class="quick-hint">${tx('Automatic NightHAWK input arbitration & mods\\ loading.')}</small>
            </div>
            <div class="glass-row-ctrl">${modsBadge}</div>
          </div>
        </div>
      </article>
    </div>
    ${renderXessBannerOnPlay()}
    ${renderMfgBannerOnPlay()}`
}

function updateQuickGraphics(): void {
  updateHeroHeader()
  const host = el('quick-graphics-body')
  if (host) host.innerHTML = renderQuickGraphicsInner()
  syncHeroBackdrop()
  renderCrashDoctor()
  updateChrome()
}

function renderFactsBarInner(): string {
  const gpuShort = compactGpuName(hardware?.gpu)
  const vram = hardware?.vramBytes != null ? formatBytes(hardware.vramBytes) : ''
  const gpuLine = vram ? `${gpuShort} · ${vram}` : gpuShort
  const gameName = config.paths.gameDir ? baseName(config.paths.gameDir) : t('Not set')
  const verifiedCount = packages.filter(p => p.status === 'Verified').length
  const totalCount = packages.length || 9
  const rtOk = runtimesChecked && verifiedCount === totalCount
  const rtLabel = !runtimesChecked
    ? t('Checking runtimes…')
    : rtOk
      ? t('{0}/{1} runtimes verified', verifiedCount, totalCount)
      : t('Missing runtimes: {0}', totalCount - verifiedCount)

  return `
    <span class="fact-item" title="${esc(hardware?.gpu ?? '')}">
      <span class="dot ok"></span>
      <span>${esc(gpuLine)}</span>
    </span>
    <button type="button" class="fact-item clickable" data-jump-settings="game" title="${esc(config.paths.gameDir)}">
      ${icons.folder}
      <span>${esc(gameName)}</span>
    </button>
    <button type="button" class="fact-item clickable" data-tab="Runtimes">
      <span class="dot ${!runtimesChecked ? 'hollow' : rtOk ? 'ok' : 'warn'}"></span>
      <span>${esc(rtLabel)}</span>
    </button>`
}

function updateFactsBar(): void {
  const bar = el('play-facts')
  if (bar) bar.innerHTML = renderFactsBarInner()
}

function renderHeroHeaderInner(): string {
  const gpuShort = compactGpuName(hardware?.gpu)
  const vram = hardware?.vramBytes != null ? formatBytes(hardware.vramBytes) : ''
  const tier = vramTierLabel()
  const gpuSummary = [gpuShort, vram, tier].filter(Boolean).join(' · ')
  const mfgLabel = hardware?.nativeMfg
    ? tx('Blackwell Native MFG')
    : isNvidiaGpu()
      ? tx('Streamline DLSS FG')
      : tx('FSR / XeSS Ready')
  const meshLabel = isMeshResidentActive() ? tx('Mesh Pipelines: Resident') : tx('Mesh Pipelines: Lean')
  const ramText = hardware?.totalRamBytes ? formatBytes(hardware.totalRamBytes) : ''
  const backdropSrc = activeBackdropImageSrc()

  return `
    ${
      backdropSrc
        ? `<div class="stealth-hero-backdrop" aria-hidden="true">
            <img class="stealth-hero-media" src="${backdropSrc}" alt="">
            <div class="stealth-hero-scrim"></div>
          </div>`
        : ''
    }
    <div class="hero-content">
      <div class="hero-copy">
        <div class="hero-eyebrow">
          <span class="hero-eyebrow-dot"></span>
          <span>${tx('Standalone D3D12 Edition')}</span>
          <span class="hero-version-tag">v${esc(boot?.appVersion || '2.5.1')}</span>
        </div>
        <h1 class="hero-title">${getPageTitleHtml()}</h1>
        <div class="hero-pills">
          <span class="hero-chip" title="${esc(hardware?.gpu ?? '')}">
            <span class="dot ok"></span>
            <span>${esc(gpuSummary)}</span>
          </span>
          <span class="hero-chip ${hardware?.nativeMfg ? 'is-ok' : ''}">
            <span class="dot ${hardware?.nativeMfg ? 'ok' : 'hollow'}"></span>
            <span>${mfgLabel}</span>
          </span>
          <span class="hero-chip ${isMeshResidentActive() ? 'is-ok' : ''}">
            <span class="dot ${isMeshResidentActive() ? 'ok' : 'hollow'}"></span>
            <span>${meshLabel}${ramText ? ` · ${esc(ramText)}` : ''}</span>
          </span>
          ${
            modsStatus.count > 0
              ? `<span class="hero-chip is-accent">
                  <span class="dot live"></span>
                  <span>${tx('NightHAWK READY')}</span>
                </span>`
              : ''
          }
        </div>
      </div>
      <div class="hero-cta">
        <button type="button" class="btn primary btn-hero-launch" id="hero-launch-btn" data-action="hero-play">
          ${icons.play}<span>${tx('LAUNCH DAIRI')}</span>
        </button>
        <button type="button" class="btn btn-hero-sec" data-process="shaders" title="${tx('Translate and cache the game\'s shaders ahead of play')}">
          ${icons.shaders}<span>${tx('Prepare Shaders')}</span>
        </button>
      </div>
    </div>`
}

function updateHeroHeader(): void {
  const host = el('stealth-hero')
  if (host) host.innerHTML = renderHeroHeaderInner()
}

function renderModConflictsBanner(onModsTab = false): string {
  if (!modsStatus.conflicts?.length) return ''
  return `
    <div class="conflict-stack" role="alert" aria-label="${tx('Pre-Launch Mod Conflict Guard')}">
      ${modsStatus.conflicts
        .map(
          conflict => `
        <div class="conflict-banner">
          <div class="conflict-banner-body">
            <span class="dot warn" style="margin-top:4px"></span>
            <div class="conflict-banner-copy">
              <strong class="conflict-banner-title">${tx('Pre-Launch Mod Conflict Guard')} · ${esc(backendText(conflict.title))}</strong>
              <span class="conflict-banner-detail">${esc(backendText(conflict.detail))}</span>
            </div>
          </div>
          <div class="quick-actions-group">
            ${
              conflict.culpritFile
                ? `<button type="button" class="btn sm primary" data-quarantine-dll="${esc(conflict.culpritFile)}">${icons.shieldCheck}<span>${tx('Quarantine')}</span></button>`
                : ''
            }
            ${
              onModsTab
                ? `<button type="button" class="btn sm" data-action="open-mods-folder">${icons.folder}<span>${tx('Open mods folder')}</span></button>`
                : `<button type="button" class="btn sm" data-nav-tab="Mods">${icons.mods}<span>${tx('Review Mods')}</span></button>`
            }
          </div>
        </div>`,
        )
        .join('')}
    </div>`
}

function renderQuickActionsBar(): string {
  return `
    <section class="quick-actions-bar" aria-label="${tx('Quick Actions')}">
      <div class="quick-actions-group">
        <button type="button" class="btn sm primary" data-action="auto-tune-pc">${icons.spark}<span>${tx('Auto-Tune for My PC')}</span></button>
        <button type="button" class="btn sm" data-action="analyze-session"${sessionBusy ? ' disabled' : ''}>${icons.info}<span>${tx('Analyze Last Session')}</span></button>
        <button type="button" class="btn sm" data-action="tune-session" title="${tx('Changes only what keeps the picture as it is, unless Performance over quality is ticked.')}"${sessionBusy ? ' disabled' : ''}>${icons.spark}<span>${tx('Tune from Last Session')}</span></button>
        <label class="switch" title="${tx('Lets Auto-Tune lower the picture for frames. Off by default.')}">
          <input type="checkbox" data-option="perfOverQuality"${config.launch.perfOverQuality ? ' checked' : ''}>
          <span class="switch-track"></span>
          <span>${tx('Performance over quality')}</span>
        </label>
        <label class="switch" title="${tx('While the game runs: the fastest power plan, no parked cores, the game above normal priority. All put back when it closes. Off by default.')}">
          <input type="checkbox" data-option="maximumPerformance"${config.launch.maximumPerformance ? ' checked' : ''}>
          <span class="switch-track"></span>
          <span>${tx('Maximum performance')}</span>
        </label>
      </div>
      <div class="quick-actions-group" role="group" aria-label="${tx('Performance preset')}">
        ${renderPerfPresetButtons()}
      </div>
      <div class="quick-actions-group">
        <button type="button" class="btn sm ghost" data-open-quick="logs">${icons.folder}<span>${tx('Logs')}</span></button>
        <button type="button" class="btn sm ghost" data-open-quick="saves">${icons.folder}<span>${tx('Saves')}</span></button>
        <button type="button" class="btn sm ghost" data-open-quick="cache">${icons.folder}<span>${tx('Shader Cache')}</span></button>
        <button type="button" class="btn sm ghost" data-open-quick="root">${icons.folder}<span>${tx('Open DAIRI Folder')}</span></button>
      </div>
      <div class="quick-actions-group">
        <button type="button" class="btn sm" data-action="export-profile">${icons.upload}<span>${tx('Export Profile')}</span></button>
        <button type="button" class="btn sm" data-action="import-profile">${icons.download}<span>${tx('Import Profile')}</span></button>
        <button type="button" class="btn sm" data-action="restore-last-good" title="${tx('Restores the settings from your last clean play session of 2+ minutes.')}"${lastGood.available ? '' : ' disabled'}>${icons.revert}<span>${tx('Restore Last Good Config')}</span></button>
      </div>
    </section>`
}

const perfPresetLabels: Record<PerfPreset, [string, string]> = {
  steady: ['Steady', 'Even frames first: frame-rate match and Reflex on, no frame generation.'],
  balanced: ['Balanced', 'The defaults.'],
  'max-fps': ['Max fps', 'Frame generation auto, Reflex boost, image boost off.'],
}

function renderPerfPresetButtons(): string {
  const active = activePerfPreset(key => values[key])
  return (Object.keys(perfPresets) as PerfPreset[])
    .map(id => {
      const [label, about] = perfPresetLabels[id]
      return `<button type="button" class="btn sm${active === id ? ' primary' : ' ghost'}" data-action="perf-preset-${id}" aria-pressed="${active === id}" title="${tx(about)}">${tx(label)}</button>`
    })
    .join('')
}

function applyPerfPreset(id: PerfPreset): void {
  for (const [key, value] of Object.entries(perfPresets[id])) {
    pendingSettingWrites[key] = value
    values[key] = value
  }
  void flushSettingWrites(t(perfPresetLabels[id][0]))
  renderPane()
}

function tuneReasonText(r: TuneReason): string {
  const a = r.args
  switch (r.code) {
    case 'none':
      return t('No finished session in the log yet: play a few minutes first')
    case 'uneven':
      return t('Uneven frames (1% low {0} of {1} fps, {2} severe hitches a minute): frame-rate match on', a[0], a[1], a[2])
    case 'latency':
      return t('Input lag {0} ms: Reflex on', a[0])
    case 'fg_auto':
      return t('A steady {0} fps base: frame generation auto', a[0])
    case 'boost':
      return t('The processor held the frames and the card had room: image boost on')
    case 'crowd':
      return t('{0} fps, processor-bound: crowds at 75%', a[0])
    case 'upscaler':
      return t('{0} fps, card-bound: upscaler {1}', a[0], t(a[1].replace(/\b\w/g, c => c.toUpperCase())))
    case 'even':
      return t('Nothing to change: the last session ran evenly enough (1% low {0} of {1} fps)', a[0], a[1])
  }
}

function renderSessionTuneBanner(): string {
  if (!sessionTune) return ''
  return `
    <section class="bench-card is-compact" aria-label="${tx('Tune from Last Session')}">
      <div class="glass-card-head">
        <h2 class="glass-card-title">${tx('Tune from Last Session')}</h2>
        <button type="button" class="btn sm ghost" data-action="dismiss-session-tune" aria-label="${tx('Dismiss')}">${icons.close}</button>
      </div>
      <p class="bench-meta-line">${esc(sessionTune.reasons.map(tuneReasonText).join(' · '))}</p>
    </section>`
}

function renderAutoTuneBanner(): string {
  if (!autoTuneResult) return ''
  const reasonsHtml = autoTuneResult.reasons
    .map(reason => `<li class="bench-meta-line">${esc(backendText(reason))}</li>`)
    .join('')
  return `
    <section class="bench-card is-compact" aria-label="${tx('Auto-Tune for My PC')}">
      <div class="glass-card-head">
        <h2 class="glass-card-title">${tx('Auto-Tune Applied')} · ${esc(hardware?.gpuArch || 'D3D12')}</h2>
        <button type="button" class="btn sm ghost" data-action="dismiss-auto-tune" aria-label="${tx('Dismiss')}">${icons.close}</button>
      </div>
      <ul style="margin:6px 0 0 18px;padding:0;display:grid;gap:4px">${reasonsHtml}</ul>
    </section>`
}

function renderSessionAnalysisSection(compact = false): string {
  const s = sessionAnalysis
  if (!s || !s.found) {
    if (!compact) return ''
    return `
      <section class="bench-card is-compact" aria-label="${tx('Session Log Analyzer')}">
        <div class="glass-card-head">
          <h2 class="glass-card-title">${tx('Session Log Analyzer')}</h2>
          <button type="button" class="btn sm" data-action="analyze-session"${sessionBusy ? ' disabled' : ''}>${icons.refresh}<span>${tx('Analyze Last Session')}</span></button>
        </div>
        <p class="bench-meta-line">${tx('Inspect launcher.log for FPS percentiles, frame-prep latency, VRAM peak, and configuration warnings.')}</p>
      </section>`
  }
  const hintsHtml = s.hints.map(h => `<li class="bench-meta-line">${esc(backendText(h))}</li>`).join('')
  return `
    <section class="bench-card${compact ? ' is-compact' : ''}" aria-label="${tx('Session Log Analyzer')}">
      <div class="glass-card-head">
        <h2 class="glass-card-title">${tx('Session Log Analyzer')}</h2>
        <button type="button" class="btn sm ghost" data-action="analyze-session"${sessionBusy ? ' disabled' : ''}>${icons.refresh}<span>${tx('Refresh')}</span></button>
      </div>
      <div class="bench-metrics-grid">
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('Median FPS')}</span>
          <span class="bench-metric-val">${s.sampleCount ? s.medianFps.toFixed(1) : '—'}</span>
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('p95 FPS')}</span>
          <span class="bench-metric-val">${s.sampleCount ? s.p95Fps.toFixed(1) : '—'}</span>
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('CPU prep')}</span>
          <span class="bench-metric-val">${s.avgPrepMs > 0 ? `${s.avgPrepMs.toFixed(1)} ms` : '—'}</span>
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('Max thin_wait')}</span>
          <span class="bench-metric-val">${s.maxThinWaitMs > 0 ? `${s.maxThinWaitMs.toFixed(1)} ms` : '—'}</span>
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('VRAM Peak')}</span>
          <span class="bench-metric-val">${s.peakVramMb ? `${s.peakVramMb} MB` : '—'}</span>
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('Warnings / Watchdog')}</span>
          <span class="bench-metric-val">${s.warnCount + s.errorCount} / ${s.watchdogAlerts}</span>
        </div>
      </div>
      ${hintsHtml ? `<ul style="margin:8px 0 0 18px;padding:0;display:grid;gap:4px">${hintsHtml}</ul>` : ''}
    </section>`
}

function renderBenchmarkSection(compact = false): string {
  const latest = benchmarkHistory.runs[0]
  if (!latest) {
    return `
      <section class="bench-card${compact ? ' is-compact' : ''}" id="bench-section" aria-label="${tx('F11 Benchmark History')}">
        <div class="glass-card-head">
          <h2 class="glass-card-title">${tx('F11 Benchmark History')}</h2>
          <button type="button" class="btn sm ghost" data-action="refresh-benchmarks">${icons.refresh}<span>${tx('Refresh')}</span></button>
        </div>
        <p class="bench-meta-line">${tx('Press F11 in-game to record a 30-second DAIRI benchmark with FPS percentiles and CPU/GPU timing.')}</p>
      </section>`
  }
  const d = benchmarkHistory.delta
  const fpsDelta = d
    ? `<span class="bench-delta ${d.fpsDeltaPct >= 0 ? 'is-good' : 'is-bad'}">${d.fpsDeltaPct >= 0 ? '+' : ''}${d.fpsDeltaPct.toFixed(1)}%</span>`
    : ''
  const low1Delta = d
    ? `<span class="bench-delta ${d.low1DeltaPct >= 0 ? 'is-good' : 'is-bad'}">${d.low1DeltaPct >= 0 ? '+' : ''}${d.low1DeltaPct.toFixed(1)}%</span>`
    : ''
  const prepDelta = d
    ? `<span class="bench-delta ${d.prepDeltaMs <= 0 ? 'is-good' : 'is-bad'}">${d.prepDeltaMs > 0 ? '+' : ''}${d.prepDeltaMs.toFixed(2)} ms</span>`
    : ''
  const thinDelta = d
    ? `<span class="bench-delta ${d.thinWaitDeltaMs <= 0 ? 'is-good' : 'is-bad'}">${d.thinWaitDeltaMs > 0 ? '+' : ''}${d.thinWaitDeltaMs.toFixed(2)} ms</span>`
    : ''
  const historyRows = benchmarkHistory.runs
    .map(
      run => `
      <tr>
        <td>${esc(run.timestamp)}</td>
        <td>${run.avgFps.toFixed(1)}</td>
        <td>${run.low1Fps.toFixed(1)}</td>
        <td>${run.low01Fps.toFixed(1)}</td>
        <td>${run.avgPrepMs.toFixed(2)} ms</td>
        <td>${run.maxThinWaitMs.toFixed(1)} ms</td>
        <td>${run.vramPeakMb} MB</td>
      </tr>`,
    )
    .join('')

  return `
    <section class="bench-card${compact ? ' is-compact' : ''}" id="bench-section" aria-label="${tx('F11 Benchmark History')}">
      <div class="glass-card-head">
        <h2 class="glass-card-title">${tx('F11 Benchmark History')}</h2>
        <div class="quick-actions-group">
          <button type="button" class="btn sm" data-action="copy-benchmark-card">${icons.copy}<span>${tx('Copy Benchmark Card')}</span></button>
          <button type="button" class="btn sm primary" data-action="copy-portwatch-report">${icons.copy}<span>${tx('Copy PortWatch Report')}</span></button>
          <button type="button" class="btn sm ghost" data-action="refresh-benchmarks" title="${tx('Refresh')}">${icons.refresh}</button>
        </div>
      </div>
      <div class="bench-metrics-grid">
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('Avg FPS')}</span>
          <span class="bench-metric-val">${latest.avgFps.toFixed(1)}</span>
          ${fpsDelta}
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('1% Low')}</span>
          <span class="bench-metric-val">${latest.low1Fps.toFixed(1)}</span>
          ${low1Delta}
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('0.1% Low')}</span>
          <span class="bench-metric-val">${latest.low01Fps.toFixed(1)}</span>
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('CPU prep')}</span>
          <span class="bench-metric-val">${latest.avgPrepMs.toFixed(2)} ms</span>
          ${prepDelta}
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('Max thin_wait')}</span>
          <span class="bench-metric-val">${latest.maxThinWaitMs.toFixed(1)} ms</span>
          ${thinDelta}
        </div>
        <div class="bench-metric">
          <span class="bench-metric-label">${tx('VRAM Peak')}</span>
          <span class="bench-metric-val">${latest.vramPeakMb} MB</span>
        </div>
      </div>
      <div class="bench-actions-row">
        <span class="bench-meta-line">${esc(latest.timestamp)} · ${latest.durationSecs.toFixed(1)}s · ${latest.frames} ${tx('frames')} · ${esc(latest.gpu)}</span>
      </div>
      ${
        benchmarkHistory.runs.length > 1
          ? `<details class="bench-history-disclosure">
              <summary><span>${tx('Recent Benchmark Runs ({0})', benchmarkHistory.runs.length)}</span><span>${icons.chevron}</span></summary>
              <table class="bench-history-table">
                <thead>
                  <tr>
                    <th>${tx('Timestamp')}</th>
                    <th>${tx('Avg FPS')}</th>
                    <th>${tx('1% Low')}</th>
                    <th>${tx('0.1% Low')}</th>
                    <th>${tx('CPU prep')}</th>
                    <th>${tx('Max thin_wait')}</th>
                    <th>${tx('VRAM Peak')}</th>
                  </tr>
                </thead>
                <tbody>${historyRows}</tbody>
              </table>
            </details>`
          : ''
      }
    </section>`
}

function renderPlay(): string {
  if (!ready) {
    return `
      <div class="play-stack">
        ${renderFirstRunSetup()}
        <footer class="facts-bar" id="play-facts">${renderFactsBarInner()}</footer>
      </div>`
  }

  return `
    <div class="play-stack">
      <section class="stealth-hero" id="stealth-hero" aria-label="DAIRI">
        ${renderHeroHeaderInner()}
      </section>

      ${renderQuickActionsBar()}
      ${renderAutoTuneBanner()}
      ${renderSessionTuneBanner()}
      ${renderSessionAnalysisSection(false)}
      ${renderModConflictsBanner(false)}

      <section class="live-panel" id="hero-telemetry" aria-label="${tx('Live game stats')}" hidden>
        <div class="live-stat">
          <span class="live-stat-label">${tx('Frame rate')}</span>
          <span class="live-stat-val" id="telemetry-fps">—</span>
        </div>
        <div class="live-stat">
          <span class="live-stat-label">${tx('Frame time')}</span>
          <span class="live-stat-val" id="telemetry-ms">—</span>
        </div>
        <div class="live-stat">
          <span class="live-stat-label">${tx('Session')}</span>
          <span class="live-stat-val" id="telemetry-elapsed">00:00</span>
        </div>
      </section>
      <div class="shader-drawer" id="shader-drawer" aria-label="${tx('Shader preparation')}" hidden>
        <div class="shader-drawer-top">
          <div class="shader-drawer-title">
            <span class="dot live"></span>
            <span>${tx('Preparing Shaders')}</span>
            <span class="shader-drawer-msg" id="shader-msg">${tx('Starting…')}</span>
          </div>
          <div class="shader-drawer-right">
            <span class="shader-pct" id="shader-pct">…</span>
            <button type="button" class="btn sm" id="shader-cancel" data-action="stop-process">${tx('Cancel')}</button>
          </div>
        </div>
        <div class="progress-track indeterminate" id="shader-track" role="progressbar" aria-label="${tx('Shader preparation progress')}">
          <div class="progress-fill" id="shader-fill"></div>
        </div>
        <dl class="shader-counters">
          <div class="shader-counter"><dt>${tx('Translated')}</dt><dd id="shader-c-translated">—</dd></div>
          <div class="shader-counter"><dt>${tx('Cached')}</dt><dd id="shader-c-cached">—</dd></div>
          <div class="shader-counter"><dt>${tx('Pipelines')}</dt><dd id="shader-c-pipelines">—</dd></div>
          <div class="shader-counter"><dt>${tx('Elapsed')}</dt><dd id="shader-c-elapsed">00:00</dd></div>
        </dl>
      </div>

      <section class="quick-card" aria-label="${tx('Quick graphics settings')}">
        <div id="quick-graphics-body">${renderQuickGraphicsInner()}</div>
      </section>

      ${renderBenchmarkSection(false)}

      <footer class="facts-bar" id="play-facts">${renderFactsBarInner()}</footer>
    </div>`
}

/* ============================================================================
 * SETTINGS VIEW (Downhill Revived Style: Clean Tabs, Flat Rows, Auto-Save)
 * ============================================================================ */

function renderTitleSettingRow(def: Definition): string {
  const isRes = def.launchOnly && def.key === 'resolution'
  const current = isRes ? config.launch.resolution : displayChoice(def.key)
  const modified = isRes ? isLaunchModified('resolution') : isTitleModified(def.key)
  const dim = getFieldDimState(def.key)
  const id = 'setting-' + def.key
  const desc = dim.disabled && dim.offHint ? dim.offHint
    : def.key === 'upscaler_mode' && isSeriesS() && !nativeAvailable()
      ? 'Series S DLAA requires DLSS and a resolution up to 2560×1440.'
      : friendlyDescriptions[def.key] ?? def.description

  let controlHtml = ''
  let cellClass = 'setting-control-cell'

  if (!isRes && (def.key === 'upscaler_sharpening' || def.key === 'gamma')) {
    const sl = formatSliderReadout(def.key, current)
    controlHtml = `
      <div class="slider-control">
        <input type="range" id="${id}" class="slider-input ${sl.isDefault ? 'is-default' : ''}"
          data-slider="${esc(def.key)}" min="${sl.min}" max="${sl.max}" step="1" value="${sl.index}"
          style="--fill:${sl.pct}%" aria-label="${tx(def.label)}"${dim.disabled ? ' disabled' : ''}>
        <span class="slider-readout ${sl.isDefault ? 'is-default' : ''}" id="slider-readout-${esc(def.key)}">${esc(sl.text)}</span>
      </div>`
  } else if (def.key === 'upscaler_mode') {
    cellClass += ' wide'
    controlHtml = renderUpscalerModeSelectHtml(id, dim.disabled)
  } else if (!isRes && segmentedTitleControls[def.key]) {
    const segOptions = def.key === 'frame_generation' ? frameGenerationOptions() : segmentedTitleControls[def.key]
    controlHtml = renderSegmentedHtml('setting', def.key, current, segOptions, dim.disabled)
  } else if (!isRes && isBinarySwitchDef(def)) {
    controlHtml = renderSegmentedHtml(
      'setting',
      def.key,
      current,
      [
        { value: 'default', label: t('Auto') },
        { value: 'off', label: t('Off') },
        { value: 'on', label: t('On') },
      ],
      dim.disabled,
    )
  } else {
    cellClass += ' wide'
    const defaultLabel = isRes
      ? defaultResolutionLabel()
      : def.defaultDetail
        ? t('Auto ({0})', formatChoiceLabel(def.defaultDetail))
        : t('Auto')
    const opts: [string, string][] = [
      ['default', defaultLabel],
      ...def.choices.map(choice => [choice, formatChoiceLabel(choice)] as [string, string]),
    ]
    const attr = isRes ? 'data-option="resolution"' : `data-setting="${esc(def.key)}"`
    controlHtml = `
      <div class="select-wrap">
        <select id="${id}" class="select-native" ${attr}${dim.disabled ? ' disabled' : ''}>
          ${opts.map(([v, l]) => `<option value="${esc(v)}"${current === v ? ' selected' : ''}>${tx(l)}</option>`).join('')}
        </select>
        <span class="select-chevron">${icons.chevron}</span>
      </div>`
  }

  return `
    <div class="setting-row ${modified ? 'is-modified' : ''} ${dim.disabled ? 'is-dimmed' : ''}" data-row-key="${esc(def.key)}">
      <div class="setting-info">
        <div class="setting-label-row">
          <label class="setting-label" for="${id}">${esc(t(def.label))}</label>
          <span class="mod-dot" title="${esc(t('Modified from default'))}"></span>
        </div>
        ${def.advanced ? '' : '<p class="setting-desc">' + tx(desc) + '</p>'}
      </div>
      <div class="${cellClass}">
        <button type="button" class="btn sm icon-only ghost revert-btn"
          data-revert-kind="${isRes ? 'option' : 'setting'}" data-revert-key="${esc(def.key)}"
          title="${tx('Reset {0}', t(def.label))}" aria-label="${tx('Reset {0}', t(def.label))}"${dim.disabled ? ' disabled' : ''}>${icons.revert}</button>
        ${controlHtml}
      </div>
    </div>`
}

function renderLaunchFieldRow(field: LaunchFieldMeta): string {
  const id = field.control === 'dll' ? 'path-mfgUnlocker' : 'option-' + field.key
  const val = config.launch[field.key]
  const modified = isLaunchModified(field.key)
  const dim = getFieldDimState(field.key)

  let desc = dim.disabled && dim.offHint ? dim.offHint : field.description
  let extraAction = ''

  if (field.key === 'useMfgUnlocker' && !dim.disabled) {
    const stack = dlssFgStackState()
    if (stack.checked) {
      if (!stack.streamlineReady || !stack.mfgReady) {
        desc = t('Requires Streamline and the frame generation unlocker.')
        extraAction = `<button type="button" class="btn sm primary" data-action="install-dlss-fg">${icons.download}<span>${tx('Install')}</span></button>`
      }
    }
  }

  if (field.control === 'textarea') {
    const strVal = String(val ?? '')
    return `
      <div class="setting-row is-path-row ${modified ? 'is-modified' : ''}" data-row-key="${esc(field.key)}">
        <div class="setting-path-head">
          <div class="setting-info">
            <div class="setting-label-row">
              <label class="setting-label" for="${id}">${tx(field.label)}</label>
              <span class="mod-dot" title="${tx('Modified from default')}"></span>
            </div>
            <p class="setting-desc">${tx(desc)}</p>
          </div>
          <button type="button" class="btn sm icon-only ghost revert-btn"
            data-revert-kind="option" data-revert-key="${esc(field.key)}"
            title="${tx('Clear {0}', t(field.label))}" aria-label="${tx('Clear {0}', t(field.label))}">${icons.revert}</button>
        </div>
        <textarea class="input" id="${id}" data-option="${esc(field.key)}" rows="3" spellcheck="false"
          style="width:100%;min-height:68px;font-family:monospace;resize:vertical;padding:8px 10px"
          placeholder="${esc(field.placeholder ?? '')}">${esc(strVal)}</textarea>
      </div>`
  }

  if (field.control === 'dll') {
    const strVal = String(val ?? '')
    return `
      <div class="setting-row is-path-row ${modified ? 'is-modified' : ''}" data-row-key="${esc(field.key)}">
        <div class="setting-path-head">
          <div class="setting-info">
            <div class="setting-label-row">
              <label class="setting-label" for="${id}">${tx(field.label)}</label>
              <span class="mod-dot" title="${tx('Modified from default')}"></span>
            </div>
            <p class="setting-desc">${tx(desc)}</p>
          </div>
          <button type="button" class="btn sm icon-only ghost revert-btn"
            data-revert-kind="option" data-revert-key="${esc(field.key)}"
            title="${tx('Clear {0}', t(field.label))}" aria-label="${tx('Clear {0}', t(field.label))}">${icons.revert}</button>
        </div>
        <div class="path-input-group">
          <input class="input" id="${id}" data-path="mfgUnlocker" spellcheck="false"
            value="${esc(strVal)}" placeholder="${tx('Auto · uses built-in mfg/MFGUnlocker.dll')}" title="${esc(strVal)}">
          ${strVal ? `<button type="button" class="btn sm icon-only ghost" data-clear-path="mfgUnlocker" title="${tx('Clear override')}" aria-label="${tx('Clear override')}">${icons.close}</button>` : ''}
          <button type="button" class="btn sm" data-pick="mfgUnlocker">${icons.folder}<span>${tx('Browse')}</span></button>
        </div>
      </div>`
  }

  let controlHtml = ''
  let cellClass = 'setting-control-cell'

  if (field.control === 'segmented' && field.choices) {
    controlHtml = renderSegmentedHtml(
      'option',
      field.key,
      String(val),
      field.choices.map(([v, l]) => ({ value: v, label: l })),
      dim.disabled,
    )
  } else if (field.control === 'select' && field.choices) {
    cellClass += ' wide'
    controlHtml = `
      <div class="select-wrap">
        <select id="${id}" class="select-native" data-option="${esc(field.key)}"${dim.disabled ? ' disabled' : ''}>
          ${field.choices.map(([v, l]) => `<option value="${esc(v)}"${String(val) === v ? ' selected' : ''}>${esc(t(l))}</option>`).join('')}
        </select>
        <span class="select-chevron">${icons.chevron}</span>
      </div>`
  } else if (field.control === 'toggle') {
    controlHtml = `
      ${extraAction}
      <label class="switch">
        <input id="${id}" type="checkbox" data-option="${esc(field.key)}"${val ? ' checked' : ''}${dim.disabled ? ' disabled' : ''}>
        <span class="switch-track"></span>
      </label>`
  } else {
    cellClass += ' num-cell'
    controlHtml = `
      <div class="num-wrap ${field.unit ? 'has-unit' : ''}">
        <input id="${id}" class="input" type="number" data-option="${esc(field.key)}"
          value="${val == null ? '' : esc(val)}"
          ${field.min != null ? `min="${field.min}"` : ''}
          ${field.max != null ? `max="${field.max}"` : ''}
          step="${field.control === 'integer' ? '1' : 'any'}"
          placeholder="${esc(t(field.placeholder ?? ''))}"${dim.disabled ? ' disabled' : ''}>
        ${field.unit ? `<span class="num-unit">${esc(field.unit)}</span>` : ''}
      </div>`
  }

  return `
    <div class="setting-row ${modified ? 'is-modified' : ''} ${dim.disabled ? 'is-dimmed' : ''}" data-row-key="${esc(field.key)}">
      <div class="setting-info">
        <div class="setting-label-row">
          <label class="setting-label" for="${id}">${esc(t(field.label))}</label>
          <span class="mod-dot" title="${esc(t('Modified from default'))}"></span>
        </div>
        <p class="setting-desc">${esc(t(desc))}</p>
      </div>
      <div class="${cellClass}">
        <button type="button" class="btn sm icon-only ghost revert-btn"
          data-revert-kind="option" data-revert-key="${esc(field.key)}"
          title="${tx('Reset {0}', t(field.label))}" aria-label="${tx('Reset {0}', t(field.label))}"${dim.disabled ? ' disabled' : ''}>${icons.revert}</button>
        ${controlHtml}
      </div>
    </div>`
}

function renderPathSettingRow(key: keyof Paths): string {
  const field = pathFields.find(f => f.key === key)!
  const val = config.paths[key]
  const st = pathStates[key]
  const dotCls = st.state === 'ok' ? 'ok' : st.state === 'optional' ? 'hollow' : 'warn'
  const stateCls = st.state === 'ok' ? 'ok' : st.state === 'optional' ? '' : 'warn'
  const clearBtn =
    field.optional && val
      ? `<button type="button" class="btn sm icon-only ghost" data-clear-path="${field.key}" title="${tx('Clear {0}', t(field.label))}" aria-label="${tx('Clear {0}', t(field.label))}">${icons.close}</button>`
      : ''

  return `
    <div class="setting-row is-path-row" data-path-row="${field.key}">
      <div class="setting-path-head">
        <div class="setting-info">
          <div class="setting-label-row">
            <span class="dot ${dotCls}" id="path-dot-${field.key}"></span>
            <label class="setting-label" for="path-${field.key}">${tx(field.label)}</label>
            <span class="path-state-inline ${stateCls}" id="path-state-${field.key}">${esc(backendText(st.detail))}</span>
          </div>
          <p class="setting-desc">${tx(field.help)}</p>
        </div>
      </div>
      <div class="path-input-group">
        <input class="input" id="path-${field.key}" data-path="${field.key}" spellcheck="false"
          value="${esc(val)}" placeholder="${tx(field.help)}" title="${esc(val)}">
        ${clearBtn}
        <button type="button" class="btn sm" data-pick="${field.key}">${icons.folder}<span>${tx('Browse')}</span></button>
      </div>
    </div>`
}

function renderFieldByKey(key: string): string {
  const def = definitions.get(key)
  if (def) return renderTitleSettingRow(def)
  const lf = launchFields.find(f => f.key === key)
  if (lf) return renderLaunchFieldRow(lf)
  return ''
}

function renderUpscalingCallout(): string {
  const nvidia = isNvidiaGpu()
  const stack = dlssFgStackState()

  if (!nvidia) {
    return `
      <div class="callout" role="note">
        <div class="callout-body">
          <span class="callout-icon">${icons.info}</span>
          <p class="callout-text">
            ${t('Try FSR Quality with 2× frame generation on AMD or Intel.')}
          </p>
        </div>
        <div class="callout-actions">
          <button type="button" class="btn sm primary" data-action="apply-best-preset">${tx('Apply FSR 2× Setup')}</button>
        </div>
      </div>`
  }

  const needsInstall = stack.checked && (!stack.streamlineReady || !stack.mfgReady)
  return `
    <div class="callout" role="note">
      <div class="callout-body">
        <span class="callout-icon">${icons.spark}</span>
        <p class="callout-text">
          ${t('Use DLSS frame generation for smoother motion on RTX cards.')}
        </p>
      </div>
      <div class="callout-actions">
        ${
          needsInstall
            ? `<button type="button" class="btn sm primary" data-action="install-dlss-fg">${icons.download}<span>${tx('Install DLSS FG + MFG')}</span></button>`
            : ''
        }
        <button type="button" class="btn sm ${needsInstall ? '' : 'primary'}" data-action="apply-best-preset">${tx('Apply RTX preset')}</button>
      </div>
    </div>`
}

function renderDlssRuntimeCallouts(): string {
  if (!runtimesChecked) return ''
  const dlssAvailable = !getFieldDimState('dlssInt8').disabled
  const fg = settingValue('frame_generation')
  const fgActive = fg !== 'default' && fg !== 'off'
  const wantsXess = settingValue('upscaler') === 'xess' || (fgActive && settingValue('frame_generator') === 'xess')
  const features = [
    { enabled: wantsXess, id: 'xess', label: 'Intel XeSS 3.0.2' },
    { enabled: dlssAvailable && settingValue('ray_reconstruction') === 'on', id: 'dlss-rr', label: t('DLSS Ray Reconstruction') },
    { enabled: dlssAvailable && config.launch.dlssInt8 !== 'off', id: 'dlss-int8', label: t('DLSS INT8 Accelerator') },
  ]
  const unavailable = !config.paths.larpExe
  const disabled = unavailable || runtimeBusy || isBusyProcess() || updateInstalling
  return features
    .filter(({ enabled, id }) => enabled && packages.some(pkg => pkg.id === id && pkg.status === 'Missing'))
    .map(({ id, label }) => `
      <div class="callout" role="note">
        <div class="callout-body">
          <span class="callout-icon">${icons.info}</span>
          <p class="callout-text">${tx('Install {0} to use this option.', label)}</p>
        </div>
        <div class="callout-actions">
          <button type="button" class="btn sm primary" data-runtime="${esc(id)}" data-unavailable="${unavailable}"${disabled ? ' disabled' : ''}>
            ${icons.download}<span>${tx('Install {0}', label)}</span>
          </button>
        </div>
      </div>`)
    .join('')
}

function formatKeyLabel(token: string): string {
  const map: Record<string, string> = {
    Mouse1: t('LMB'),
    Mouse2: t('RMB'),
    Mouse3: t('MMB'),
    Mouse4: t('MB4'),
    Mouse5: t('MB5'),
    WheelUp: t('Wheel ↑'),
    WheelDown: t('Wheel ↓'),
    CapsLock: 'Caps',
    Backspace: 'Bksp',
    Left: '←',
    Up: '↑',
    Right: '→',
    Down: '↓',
  }
  if (map[token]) return map[token]
  if (/^0x[0-9a-f]{2}$/i.test(token)) {
    const code = Number.parseInt(token.slice(2), 16)
    if (code >= 0x70 && code <= 0x7b) return `F${code - 0x6f}`
    if (code >= 0x60 && code <= 0x69) return `Num${code - 0x60}`
    const vkNames: Record<number, string> = {
      0x14: 'Caps',
      0x21: 'PgUp',
      0x22: 'PgDn',
      0x23: 'End',
      0x24: 'Home',
      0x2d: 'Ins',
      0x2e: 'Del',
      0xa0: 'LShift',
      0xa1: 'RShift',
      0xa2: 'LCtrl',
      0xa3: 'RCtrl',
      0xa4: 'LAlt',
      0xa5: 'RAlt',
      0xba: ';',
      0xbb: '=',
      0xbc: ',',
      0xbd: '-',
      0xbe: '.',
      0xbf: '/',
      0xc0: '`',
      0xdb: '[',
      0xdc: '\\',
      0xdd: ']',
      0xde: "'",
    }
    if (vkNames[code]) return vkNames[code]
  }
  return token
}

function domKeyToToken(event: KeyboardEvent): string | null {
  const { code, key } = event
  if (/^Key([A-Z])$/.test(code)) return code.slice(3)
  if (/^Digit([0-9])$/.test(code)) return code.slice(5)
  if (key.length === 1 && /^[a-z0-9]$/i.test(key)) return key.toUpperCase()
  const named: Record<string, string> = {
    Backspace: 'Backspace',
    Tab: 'Tab',
    Enter: 'Enter',
    NumpadEnter: 'Enter',
    ShiftLeft: 'Shift',
    ShiftRight: 'Shift',
    ControlLeft: 'Ctrl',
    ControlRight: 'Ctrl',
    AltLeft: 'Alt',
    AltRight: 'Alt',
    CapsLock: 'CapsLock',
    Space: 'Space',
    ArrowLeft: 'Left',
    ArrowUp: 'Up',
    ArrowRight: 'Right',
    ArrowDown: 'Down',
  }
  if (named[code]) return named[code]
  if (/^F([1-9]|1[0-2])$/.test(code)) {
    return code
  }
  if (/^Numpad([0-9])$/.test(code)) {
    return 'Num' + code.slice(6)
  }
  const extraVk: Record<string, number> = {
    CapsLock: 0x14,
    PageUp: 0x21,
    PageDown: 0x22,
    End: 0x23,
    Home: 0x24,
    Insert: 0x2d,
    Delete: 0x2e,
    Semicolon: 0xba,
    Equal: 0xbb,
    Comma: 0xbc,
    Minus: 0xbd,
    Period: 0xbe,
    Slash: 0xbf,
    Backquote: 0xc0,
    BracketLeft: 0xdb,
    Backslash: 0xdc,
    BracketRight: 0xdd,
    Quote: 0xde,
  }
  if (extraVk[code] != null) {
    return '0x' + extraVk[code].toString(16).toUpperCase().padStart(2, '0')
  }
  return null
}

function mouseButtonToToken(button: number): string | null {
  switch (button) {
    case 0:
      return 'Mouse1'
    case 2:
      return 'Mouse2'
    case 1:
      return 'Mouse3'
    case 3:
      return 'Mouse4'
    case 4:
      return 'Mouse5'
    default:
      return null
  }
}

async function refreshBindings(notify = false): Promise<void> {
  bindingsLoading = true
  bindingsError = undefined
  try {
    const payload = await invoke<BindingsPayload>('load_bindings', {
      bindingsPath: config.paths.bindings,
      gameDir: config.paths.gameDir,
    })
    bindingsState = payload.bindings
    bindingsPath = payload.path
    bindingsExists = payload.exists
    if (notify) setNotice(t('Reloaded bindings.ini from disk.'))
  } catch (error) {
    bindingsError = error instanceof Error ? error.message : String(error)
    if (notify) setNotice(error, true)
  } finally {
    bindingsLoading = false
    if (tab === 'Settings' && settingsTab === 'keybinds') drawSettingsTabContent()
  }
}

async function persistBindings(label = t('Saved')): Promise<void> {
  if (!bindingsState) return
  savingCount++
  updateSyncPill()
  try {
    const payload = await invoke<BindingsPayload>('save_bindings', {
      bindingsPath: config.paths.bindings,
      gameDir: config.paths.gameDir,
      bindings: bindingsState,
    })
    bindingsState = payload.bindings
    bindingsPath = payload.path
    bindingsExists = payload.exists
    bindingsError = undefined
    if (!config.paths.bindings && payload.path) {
      config.paths.bindings = payload.path
      await invoke<void>('save_config', { config })
    }
    flashSaved(label)
  } catch (error) {
    setNotice(error, true)
  } finally {
    savingCount = Math.max(0, savingCount - 1)
    updateSyncPill()
  }
}

function scheduleBindingsSave(label = t('Saved'), delay = 180): void {
  window.clearTimeout(bindingsSaveTimer)
  bindingsSaveTimer = window.setTimeout(() => {
    void persistBindings(label)
  }, delay)
}

function commitCapturedKey(token: string): void {
  if (!capturingBind || !bindingsState) return
  const { action, index } = capturingBind
  capturingBind = null
  const current = [...(bindingsState.keys[action] ?? [])]
  const existingIdx = current.findIndex(k => k.toLowerCase() === token.toLowerCase())
  if (index === null) {
    if (existingIdx === -1) current.push(token)
  } else {
    if (existingIdx !== -1 && existingIdx !== index) {
      current.splice(existingIdx, 1)
    }
    const targetIdx = Math.min(index, current.length)
    if (targetIdx < current.length) current[targetIdx] = token
    else current.push(token)
  }
  bindingsState.keys[action] = current
  drawSettingsTabContent()
  void persistBindings(t('Keybind saved'))
}

function activeBackdropMode(): BackdropMode {
  const mode = config?.theme?.backdropMode
  if (mode === 'classic' || mode === 'carbon' || mode === 'custom') return mode
  return config?.theme?.heroBackdrop === false ? 'carbon' : 'classic'
}

function activeBackdropImageSrc(): string | null {
  const mode = activeBackdropMode()
  if (mode === 'carbon') return null
  if (mode === 'custom') return customBackdropDataUri || heroBackdropUrl
  return heroBackdropUrl
}

function syncHeroBackdrop(): void {
  const ws = el('workspace')
  const layer = el('hero-backdrop-layer')
  const img = layer?.querySelector<HTMLImageElement>('.hero-backdrop-img')
  const src = activeBackdropImageSrc()
  if (img && src) img.src = src
  // On Play (ready), the open Sonata showcase lives inside .stealth-hero with zero blur;
  // on Set up DAIRI (Play, !ready), show the full crisp workspace backdrop unsubdued;
  // on other tabs, keep the image razor-sharp (zero blur) and gently dimmed behind cards.
  const showWorkspaceLayer = Boolean(src) && !(tab === 'Play' && ready)
  const isSubdued = showWorkspaceLayer && tab !== 'Play'
  if (ws) ws.classList.toggle('has-hero-backdrop', showWorkspaceLayer)
  if (layer) {
    layer.hidden = !showWorkspaceLayer
    layer.classList.toggle('hero-backdrop-subdued', isSubdued)
  }
}

function renderCrashDoctor(): void {
  const host = el('crash-doctor-host')
  if (!host) return
  if (!crashReport) {
    host.hidden = true
    host.innerHTML = ''
    return
  }
  host.hidden = false
  const copyLabel = crashReportCopied ? tx('Sanitized report copied') : tx('Copy Sanitized Bug Report')
  const busy = isBusyProcess() || runtimeBusy || !ready
  host.innerHTML = `
    <article class="crash-doctor-card" aria-label="${tx('Crash Doctor')}">
      <div class="crash-doctor-head">
        <div class="crash-doctor-badges">
          <span class="crash-doctor-tag">${tx('Crash Doctor')}</span>
          <span class="crash-doctor-cat">${esc(crashReport.category)}</span>
          ${crashReport.culpritModule ? `<span class="crash-doctor-cat">${tx('Culprit: {0}', crashReport.culpritModule)}</span>` : ''}
          <span class="crash-doctor-code">${tx('Exit code {0}', crashReport.exitCode)}</span>
        </div>
        <button type="button" class="btn sm ghost" data-action="dismiss-crash-report" aria-label="${tx('Dismiss')}">
          ${icons.close}
        </button>
      </div>
      <h3 class="crash-doctor-title">${esc(crashReport.title)}</h3>
      <p class="crash-doctor-summary">${esc(backendText(crashReport.summary))}</p>
      <p class="crash-doctor-suggestion">${esc(crashReport.suggestion)}</p>
      <div class="crash-doctor-actions">
        <button type="button" class="btn sm primary" data-action="launch-safe-mode" title="${tx('Launch once with mods disabled and Async Submit-Ahead off.')}"${busy ? ' disabled' : ''}>
          ${icons.shieldCheck}<span>${tx('Launch Safe Mode')}</span>
        </button>
        <button type="button" class="btn sm" data-action="copy-crash-report">
          ${crashReportCopied ? icons.check : icons.copy}<span>${copyLabel}</span>
        </button>
        <button type="button" class="btn sm" data-action="open-logs">
          ${icons.folder}<span>${tx('Open Logs Folder')}</span>
        </button>
      </div>
    </article>`
}

/** One stat of the health summary, coloured by `level`. */
function healthStat(label: string, value: string, level: 'ok' | 'warn' | 'bad' | 'info'): string {
  return `
        <div class="storage-stat" data-level="${level}">
          <span class="storage-stat-label">${label}</span>
          <span class="storage-stat-val">${value}</span>
        </div>`
}

function renderStreamingHealth(): string {
  const h = streamingHealth
  const tri = (value: StreamingHealth['hags']): [string, 'ok' | 'warn' | 'info'] =>
    value === 'on' ? [tx('On'), 'ok'] : value === 'off' ? [tx('Off'), 'warn'] : [tx('Unknown'), 'info']
  let stats = ''
  if (h) {
    const [hags, hagsLevel] = tri(h.hags)
    const [rebar, rebarLevel] = tri(h.rebar)
    const pagefile = h.pagefile === 'ok' ? tx('OK') : h.pagefile === 'info' ? tx('Unknown') : tx('Needs attention')
    const s = h.store
    const store =
      s.state === 'healthy' ? tx('Healthy ({0} entries)', s.entries.toLocaleString(getLanguage()))
      : s.state === 'missing' ? tx('Not created yet')
      : s.state === 'rebuild' ? tx('Rebuilt at next start (another decoder)')
      : s.state === 'torn' ? tx('Last write unfinished (trimmed at next start)')
      : tx('{0} damaged records (replaced as you play)', s.damaged.toLocaleString(getLanguage()))
    const storeLevel = s.state === 'healthy' ? 'ok' : s.state === 'damaged' ? 'warn' : 'info'
    const shaders = h.foreignShaderFiles > 0
      ? tx("{0} files ({1} not DAIRI's)", h.shaderReplacements, h.foreignShaderFiles)
      : tx('{0} files', h.shaderReplacements)
    stats = `
      <div class="storage-grid">
        ${healthStat(tx('Hardware GPU Scheduling'), hags, hagsLevel)}
        ${healthStat(tx('Resizable BAR'), rebar, rebarLevel)}
        ${healthStat(tx('Pagefile'), pagefile, h.pagefile === 'ok' ? 'ok' : h.pagefile === 'info' ? 'info' : 'warn')}
        ${healthStat(tx('DirectStorage Store'), store, storeLevel)}
        ${healthStat(tx('Shader Replacements'), shaders, h.foreignShaderFiles > 0 ? 'warn' : 'ok')}
      </div>`
  }
  return `
      <div class="flat-rows">
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Storage & Streaming Health')}</span></div>
            <p class="setting-desc">${tx('Checks the settings and files that decide how smoothly the game streams. The diagnostic bundle has your user name and profile paths removed before it is copied.')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="quick-actions-group">
              <button type="button" class="btn sm" data-action="check-streaming-health"${healthBusy ? ' disabled' : ''}>${icons.shieldCheck}<span>${tx('Check Health')}</span></button>
              <button type="button" class="btn sm" data-action="copy-diagnostic-bundle"${healthBusy ? ' disabled' : ''}>${icons.copy}<span>${tx('Copy Sanitized Diagnostic Bundle')}</span></button>
            </div>
          </div>
        </div>
      </div>${stats}`
}

function renderStorageInspectorSection(): string {
  const info = storageInfo
  const busy = storageBusy || isBusyProcess()
  const staleDisabled = busy || !info || info.staleTempFiles === 0
  return `
    <div class="adv-section">
      <div class="glass-card-head" style="border-bottom:0;padding-bottom:6px">
        <h3 class="adv-section-title" style="margin:0">${tx('Cache & Storage Inspector')}</h3>
        <div class="quick-actions-group">
          <button type="button" class="btn sm ghost" data-action="refresh-storage"${storageBusy ? ' disabled' : ''}>${icons.refresh}<span>${tx('Refresh')}</span></button>
          <button type="button" class="btn sm" data-action="clear-stale-temp"${staleDisabled ? ' disabled' : ''}>${icons.close}<span>${tx('Clear Stale Temp')}</span></button>
          <button type="button" class="btn sm" data-action="clear-dstorage-cache"${busy || !info || info.dstorageCacheBytes === 0 ? ' disabled' : ''} title="${tx('Removes the game data kept ready to use. The next run unpacks it again and refills the cache.')}">${icons.close}<span>${tx('Clear DirectStorage Cache')}</span></button>
        </div>
      </div>
      <div class="storage-grid">
        <div class="storage-stat">
          <span class="storage-stat-label">${tx('Shader Cache')}</span>
          <span class="storage-stat-val">${info ? esc(formatBytes(info.shaderCacheBytes)) : '—'}</span>
        </div>
        <div class="storage-stat">
          <span class="storage-stat-label">${tx('Compiled Pipelines')}</span>
          <span class="storage-stat-val">${info ? esc(info.compiledPipelineCount.toLocaleString(getLanguage())) : '—'}</span>
        </div>
        <div class="storage-stat">
          <span class="storage-stat-label">${tx('DirectStorage Cache')}</span>
          <span class="storage-stat-val">${info ? esc(formatBytes(info.dstorageCacheBytes)) : '—'}</span>
        </div>
        <div class="storage-stat">
          <span class="storage-stat-label">${tx('Stale Temp Files')}</span>
          <span class="storage-stat-val">${info ? `${esc(formatBytes(info.staleTempBytes))} (${info.staleTempFiles})` : '—'}</span>
        </div>
      </div>
      ${renderStreamingHealth()}
      <div class="flat-rows">
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Profile Backup & Transfer')}</span></div>
            <p class="setting-desc">${tx('Export or import launcher preferences, settings.ini, and bindings.ini as a portable .dairi-profile.json bundle.')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="quick-actions-group">
              <button type="button" class="btn sm" data-action="export-profile">${icons.upload}<span>${tx('Export Profile')}</span></button>
              <button type="button" class="btn sm" data-action="import-profile">${icons.download}<span>${tx('Import Profile')}</span></button>
              <button type="button" class="btn sm" data-action="restore-last-good"${lastGood.available ? '' : ' disabled'}>${icons.revert}<span>${tx('Restore Last Good Config')}</span></button>
            </div>
          </div>
        </div>
      </div>
    </div>`
}

function renderAppearanceSection(): string {
  const active = detectActivePreset(config.theme)
  const custom = hasCustomTokenOverrides(config.theme)
  const preset = getPreset(active)
  const resolved = resolveEffectiveTokens(config.theme)
  const mode = activeBackdropMode()
  const backdropOn = mode !== 'carbon'
  const backdropOpacity = Math.min(85, Math.max(35, Math.round(config.theme.backdropOpacity ?? 75)))
  const backdropPct = ((backdropOpacity - 35) / (85 - 35)) * 100
  const customPathName = config.theme.customBackdropPath ? baseName(config.theme.customBackdropPath) : ''
  const chips = PALETTE_PRESETS.map(p => {
    const pressed = p.id === active && !custom
    return `<button type="button" class="theme-chip" data-preset="${p.id}" aria-pressed="${pressed}" title="${tx(p.tagline)}">
      <span class="theme-chip-dots" aria-hidden="true">
        <span style="background:${p.tokens.bg}"></span>
        <span style="background:${p.tokens.surface}"></span>
        <span style="background:${p.tokens.accent}"></span>
      </span>
      <span>${tx(p.name)}</span>
    </button>`
  }).join('')

  const currentLang = config.language
  const langSelectHtml = `
    <div class="select-wrap">
      <select id="launcher-language" class="select-native" data-launcher-language="1">
        ${LAUNCHER_LANGUAGES.map(([code, label]) => `<option value="${esc(code)}"${currentLang === code ? ' selected' : ''}>${esc(code === 'auto' ? t(label) : label)}</option>`).join('')}
      </select>
      <span class="select-chevron">${icons.chevron}</span>
    </div>`

  return `
    <div class="adv-section">
      <h3 class="adv-section-title">${esc(t('Appearance & Language'))}</h3>
      <div class="flat-rows">
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row">
              <label class="setting-label" for="launcher-language">${esc(t('Launcher Language'))}</label>
            </div>
            <p class="setting-desc">${esc(t('System Default follows Windows.'))}</p>
          </div>
          <div class="setting-control-cell wide">${langSelectHtml}</div>
        </div>
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row">
              <span class="setting-label">${esc(t('Interface size'))}</span>
            </div>
            <p class="setting-desc">${esc(t('Auto scales text and controls to fit the window.'))}</p>
          </div>
          <div class="setting-control-cell">${renderUiScaleControl()}</div>
        </div>
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row">
              <span class="setting-label">${esc(t('Color Theme'))}</span>
            </div>
            <p class="setting-desc">${esc(t('Changes colors in the launcher and game overlays.'))}</p>
          </div>
          <div class="setting-control-cell">
            <div class="theme-presets-inline">${chips}</div>
          </div>
        </div>
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row">
              <span class="setting-label">${esc(t('Hero Backdrop'))}</span>
            </div>
            <p class="setting-desc">${esc(t('Switch between the DAIRI Classic 16:9 showcase, Pure Crimson Carbon, or a custom local image.'))}</p>
          </div>
          <div class="setting-control-cell">
            <div class="segmented" role="radiogroup" aria-label="${tx('Hero Backdrop')}">
              <button type="button" class="seg-btn" data-backdrop-mode="classic" aria-pressed="${mode === 'classic'}">${tx('DAIRI Classic 16:9')}</button>
              <button type="button" class="seg-btn" data-backdrop-mode="carbon" aria-pressed="${mode === 'carbon'}">${tx('Pure Crimson Carbon')}</button>
              <button type="button" class="seg-btn" data-backdrop-mode="custom" aria-pressed="${mode === 'custom'}">${tx('Custom Image')}</button>
            </div>
          </div>
        </div>
        ${
          mode === 'custom'
            ? `<div class="setting-row">
                <div class="setting-info">
                  <div class="setting-label-row"><span class="setting-label">${tx('Custom Backdrop Image')}</span></div>
                  <p class="setting-desc">${tx('Choose a local JPEG, PNG, or WebP image (up to 12 MB).')}</p>
                </div>
                <div class="setting-control-cell">
                  <div class="backdrop-custom-row">
                    <span class="backdrop-custom-name" title="${esc(config.theme.customBackdropPath)}">${esc(customPathName || t('No custom image selected'))}</span>
                    <button type="button" class="btn sm primary" data-action="pick-custom-backdrop">${icons.folder}<span>${tx('Choose Image')}</span></button>
                  </div>
                </div>
              </div>`
            : ''
        }
        <div class="setting-row${backdropOn ? '' : ' is-disabled'}">
          <div class="setting-info">
            <div class="setting-label-row">
              <label class="setting-label" for="backdrop-opacity-slider">${esc(t('Backdrop Opacity'))}</label>
            </div>
            <p class="setting-desc">${esc(t('Adjusts hero backdrop visibility (35%–85%).'))}</p>
          </div>
          <div class="setting-control-cell">
            <div class="slider-control">
              <input type="range" id="backdrop-opacity-slider" class="slider-input" data-theme-opacity="1"
                min="35" max="85" step="1" value="${backdropOpacity}" style="--fill:${backdropPct.toFixed(1)}%"
                aria-label="${tx('Backdrop Opacity')}"${backdropOn ? '' : ' disabled'}>
              <span class="slider-readout" id="backdrop-opacity-readout">${backdropOpacity}%</span>
            </div>
          </div>
        </div>
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row">
              <span class="setting-label">${esc(t('Palette Studio'))}</span>
            </div>
            <p class="setting-desc">${esc(t('Customize individual colors.'))}</p>
          </div>
          <div class="setting-control-cell">
            <button type="button" class="palette-trigger" id="palette-trigger"
              data-action="open-palette" aria-haspopup="dialog" aria-expanded="${paletteOpen}" aria-controls="palette-drawer">
              <span class="swatch-trio" id="palette-trigger-swatches" aria-hidden="true">
                ${[resolved.bg, resolved.surface, resolved.accent].map(c => `<span class="swatch-dot" style="background:${c}"></span>`).join('')}
              </span>
              <span id="palette-trigger-name">${esc(custom ? t('{0} (Custom)', t(preset.name)) : t(preset.name))}</span>
            </button>
          </div>
        </div>
      </div>
    </div>`
}

function renderKeybindsTab(): string {
  if (bindingsLoading && !bindingsState) {
    return `<div class="empty-state">${tx('Loading bindings.ini…')}</div>`
  }
  if (!bindingsState) {
    return `<div class="empty-state">${esc(bindingsError ? backendText(bindingsError) : t('Could not load bindings.ini.'))}
      <div style="margin-top:10px"><button type="button" class="btn sm" data-action="reload-bindings">${icons.refresh}<span>${tx('Retry')}</span></button></div>
    </div>`
  }
  const b = bindingsState
  const aimSliderPct = Math.max(0, Math.min(100, ((b.aimSensitivity - 0.0001) / (0.01 - 0.0001)) * 100))
  const stickSliderPct = Math.max(0, Math.min(100, ((b.sensitivity - 0.01) / (0.5 - 0.01)) * 100))

  const groupsHtml = keybindGroups
    .map(group => {
      const rowsHtml = group.actions
        .map(action => {
          const bound = b.keys[action.key] ?? []
          const isCapturingHere = capturingBind?.action === action.key
          const pillsHtml = bound
            .map((token, idx) => {
              if (isCapturingHere && capturingBind?.index === idx) {
                return `<span class="kb-capture-box">
                  <span class="kb-capture-prompt">${tx('Press key / mouse…')}</span>
                  <button type="button" class="btn sm ghost" data-kb-bind-esc="1" title="${tx('Bind Escape key')}">Esc</button>
                  <button type="button" class="btn sm ghost" data-kb-cancel="1">${tx('Cancel')}</button>
                </span>`
              }
              return `<span class="kb-pill">
                <button type="button" class="kb-pill-key" data-kb-capture="${esc(action.key)}" data-kb-index="${idx}" title="${tx('Click to rebind ({0})', token)}">${esc(formatKeyLabel(token))}</button>
                <button type="button" class="kb-pill-remove" data-kb-remove="${esc(action.key)}" data-kb-index="${idx}" aria-label="${tx('Remove {0} from {1}', token, t(action.label))}">${icons.close}</button>
              </span>`
            })
            .join('')

          const addCaptureHtml =
            isCapturingHere && capturingBind?.index === null
              ? `<span class="kb-capture-box">
                  <span class="kb-capture-prompt">${tx('Press key / mouse…')}</span>
                  <button type="button" class="btn sm ghost" data-kb-bind-esc="1" title="${tx('Bind Escape key')}">Esc</button>
                  <button type="button" class="btn sm ghost" data-kb-cancel="1">${tx('Cancel')}</button>
                </span>`
              : `<button type="button" class="kb-add-btn" data-kb-capture="${esc(action.key)}">${bound.length ? t('+ Add') : t('+ Bind')}</button>`

          return `
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-label-row">
                  <span class="setting-label">${tx(action.label)}</span>
                  <span class="kb-pad-tag">${tx(action.pad)}</span>
                </div>
                <p class="setting-desc">${tx(action.description)}</p>
              </div>
              <div class="setting-control-cell">
                <div class="kb-pills">${pillsHtml}${addCaptureHtml}</div>
              </div>
            </div>`
        })
        .join('')

      if (group.collapsible) {
        return `
          <details class="card adv-disclosure" id="kb-look-disclosure"${lookKeysOpen ? ' open' : ''}>
            <summary>
              <span class="card-head-left">
                <span class="card-title">${tx(group.title)}</span>
                <span class="card-subtitle">${tx('Hold Alt + mouse or use I/J/K/L for 360° minigames (hotwiring, lockpicking, fishing)')}</span>
              </span>
              <span class="chevron">${icons.chevron}</span>
            </summary>
            <div class="flat-rows inset">${rowsHtml}</div>
          </details>`
      }

      return `
        <div class="adv-section">
          <h3 class="adv-section-title">${tx(group.title)}</h3>
          <div class="flat-rows">${rowsHtml}</div>
        </div>`
    })
    .join('')

  return `
    <div class="kb-toolbar">
      <div class="kb-toolbar-meta">
        <span class="kb-toolbar-path" title="${esc(bindingsPath)}">${esc(bindingsPath || 'bindings.ini')}${bindingsExists ? '' : tx(' (will be created on edit)')}</span>
        <span class="kb-toolbar-hint">${tx('Click any binding to rebind with keyboard, mouse buttons (LMB–MB5), or scroll wheel. Esc cancels capture.')}</span>
      </div>
      <button type="button" class="btn sm ghost" data-action="reload-bindings" title="${tx('Reload bindings.ini from disk')}">
        ${icons.refresh}<span>${tx('Reload')}</span>
      </button>
    </div>

    <div class="callout">
      <div class="callout-body">
        <span class="callout-icon">${icons.info}</span>
        <span class="callout-text">${t('Choose Classic in the game’s controller settings to match these keys.')}</span>
      </div>
    </div>

    <div class="adv-section">
      <h3 class="adv-section-title">${tx('DualSense Controller')}</h3>
      <div class="flat-rows">${dualsenseFields.map(renderFieldByKey).join('')}</div>
    </div>

    <div class="adv-section">
      <h3 class="adv-section-title">${tx('Mouse, Aim & Sprint')}</h3>
      <div class="flat-rows">
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Native 1:1 Mouse Aim')}</span></div>
            <p class="setting-desc">${tx('Hooks the game camera for raw 1:1 mouse input without stick acceleration.')}</p>
          </div>
          <div class="setting-control-cell">
            <label class="switch">
              <input type="checkbox" data-kb-bool="nativeAim"${b.nativeAim ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('1:1 Aim Sensitivity')}</span></div>
            <p class="setting-desc">${tx('Radians per mouse count when Native 1:1 Aim is enabled (default 0.0015).')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="kb-sens-control">
              <input type="range" class="range" data-kb-range="aimSensitivity" min="0.0001" max="0.01" step="0.0001"
                value="${Math.min(0.01, Math.max(0.0001, b.aimSensitivity))}" style="--fill:${aimSliderPct}%">
              <input type="number" class="input num" data-kb-num="aimSensitivity" min="0.00005" max="0.05" step="0.0001"
                value="${b.aimSensitivity}">
            </div>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Stick Look Sensitivity')}</span></div>
            <p class="setting-desc">${tx('Fallback right-stick deflection per pixel when Native Aim is off or in weapon wheel (default 0.135).')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="kb-sens-control">
              <input type="range" class="range" data-kb-range="sensitivity" min="0.01" max="0.5" step="0.005"
                value="${Math.min(0.5, Math.max(0.01, b.sensitivity))}" style="--fill:${stickSliderPct}%">
              <input type="number" class="input num" data-kb-num="sensitivity" min="0.005" max="5" step="0.005"
                value="${b.sensitivity}">
            </div>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Invert Y-Axis')}</span></div>
            <p class="setting-desc">${tx('Swaps vertical up and down look direction for 1:1 mouse aim.')}</p>
          </div>
          <div class="setting-control-cell">
            <label class="switch">
              <input type="checkbox" data-kb-bool="invertY"${b.invertY ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Menu & Map Mouse Cursor')}</span></div>
            <p class="setting-desc">${tx('Enables hover selection, left/right click, wheel scroll, and map dragging with the mouse.')}</p>
          </div>
          <div class="setting-control-cell">
            <label class="switch">
              <input type="checkbox" data-kb-bool="menuMouse"${b.menuMouse ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('On-Screen Button Prompts')}</span></div>
            <p class="setting-desc">${tx('Shows PC keyboard key caps matching your bindings.ini, PlayStation symbols, or Xbox icons (applies on next launch).')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="segmented" role="radiogroup" aria-label="${tx('Button Prompts')}">${promptStyleOptions
              .map(
                opt =>
                  `<button type="button" class="seg-btn" data-kb-prompts="${esc(opt.value)}" aria-pressed="${b.prompts === opt.value}">${tx(opt.label)}</button>`,
              )
              .join('')}</div>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Native PC Actions')}</span></div>
            <p class="setting-desc">${tx('Use the game’s keyboard controls for driving and other actions.')}</p>
          </div>
          <div class="setting-control-cell">
            <label class="switch">
              <input type="checkbox" data-kb-bool="nativeActions"${b.nativeActions ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Scroll-Wheel Weapon Switch')}</span></div>
            <p class="setting-desc">${tx('Scroll wheel cycles weapons on foot and items inside the Weapon Wheel (Map zoom and Menus unaffected).')}</p>
          </div>
          <div class="setting-control-cell">
            <label class="switch">
              <input type="checkbox" data-kb-bool="wheelWeaponSwitch"${b.wheelWeaponSwitch ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Per-Seat Keyboard Driving & Aircraft')}</span></div>
            <p class="setting-desc">${tx('W/S gas & brake, Space handbrake (cars) / boat jump (boats) / Auto Drive (Cinematic), Q/E aircraft yaw. F5 toggles off live.')}</p>
          </div>
          <div class="setting-control-cell">
            <label class="switch">
              <input type="checkbox" data-kb-bool="keyboardDriving"${b.keyboardDriving ? ' checked' : ''}>
              <span class="switch-track"></span>
            </label>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Vehicle Camera Auto-Center')}</span></div>
            <p class="setting-desc">${tx('Auto holds the camera free for 1.5s after mouse motion (GTA V PC feel). F8 cycles live in-game.')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="segmented" role="radiogroup" aria-label="${tx('Vehicle Camera Auto-Center')}">${autoCenterOptions
              .map(
                opt =>
                  `<button type="button" class="seg-btn" data-kb-autocenter="${esc(opt.value)}" aria-pressed="${b.vehicleAutoCenter === opt.value}">${tx(opt.label)}</button>`,
              )
              .join('')}</div>
          </div>
        </div>

        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Sprint Mode')}</span></div>
            <p class="setting-desc">${tx('Only used if you bind an extra Auto-Sprint key (Shift already sprints on Classic via A).')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="segmented" role="radiogroup" aria-label="${tx('Sprint Mode')}">${sprintModeOptions
              .map(
                opt =>
                  `<button type="button" class="seg-btn" data-kb-sprint="${esc(opt.value)}" aria-pressed="${b.sprintMode === opt.value}">${tx(opt.label)}</button>`,
              )
              .join('')}</div>
          </div>
        </div>
      </div>
    </div>

    ${groupsHtml}`
}

function drawSettingsTabContent(): void {
  const host = el('settings-content')
  if (!host) return

  // Update underline tabs active state
  for (const btn of document.querySelectorAll<HTMLButtonElement>('[data-settings-tab]')) {
    const active = btn.dataset.settingsTab === settingsTab
    btn.setAttribute('aria-selected', String(active))
  }

  // Update Reset Tab button label/visibility
  const resetBtn = el<HTMLButtonElement>('reset-tab-btn')
  if (resetBtn) {
    resetBtn.hidden = settingsTab === 'game'
  }

  if (settingsTab === 'graphics') {
    host.innerHTML = `
      <div class="adv-section" style="margin-top:0;margin-bottom:14px">
        <h3 class="adv-section-title">${esc(t('Settings Presets'))}</h3>
        <div class="setting-row">
          <div class="setting-info">
            <div class="setting-label-row"><span class="setting-label">${tx('Quick Quality Preset')}</span></div>
            <p class="setting-desc">${tx('Applies a balanced set of profile, upscaling, texture, and world density settings.')}</p>
          </div>
          <div class="setting-control-cell">
            <div class="segmented" role="group" aria-label="${tx('Settings Presets')}">
              <button type="button" class="seg-btn" data-graphics-preset="performance">${tx('Performance')}</button>
              <button type="button" class="seg-btn" data-graphics-preset="balanced">${tx('Balanced')}</button>
              <button type="button" class="seg-btn" data-graphics-preset="quality">${tx('Quality')}</button>
              <button type="button" class="seg-btn" data-graphics-preset="ultra">${tx('Ultra')}</button>
            </div>
          </div>
        </div>
      </div>
      <div class="flat-rows">${graphicsTabFields.map(renderFieldByKey).join('')}</div>
      <div class="adv-section">
        <h3 class="adv-section-title">${esc(t('Post-Processing & Screen Effects'))}</h3>
        <div class="flat-rows">${postfxFields.map(renderFieldByKey).join('')}</div>
      </div>
      <div class="adv-section">
        <h3 class="adv-section-title">${esc(t('World & Performance'))}</h3>
        <div class="flat-rows">${worldFields.map(renderFieldByKey).join('')}</div>
      </div>`
    return
  }

  if (settingsTab === 'upscaling') {
    host.innerHTML = `
      ${renderUpscalingCallout()}
      ${renderDlssRuntimeCallouts()}
      <div class="flat-rows">${upscalingTabFields.map(renderFieldByKey).join('')}</div>`
    return
  }

  if (settingsTab === 'keybinds') {
    if (!bindingsState && !bindingsLoading && !bindingsError) {
      void refreshBindings()
    }
    host.innerHTML = renderKeybindsTab()
    return
  }

  if (settingsTab === 'game') {
    if (!storageInfo && !storageBusy) void refreshStorage(false)
    host.innerHTML = `
      ${renderAppearanceSection()}
      <div class="flat-rows">
        ${gameTabLaunchFields.map(renderFieldByKey).join('')}
      </div>
      ${renderStorageInspectorSection()}
      <div class="adv-section">
        <h3 class="adv-section-title">${esc(t('Paths & Driver Profile'))}</h3>
        <div class="flat-rows">
          ${gameTabPathKeys.map(renderPathSettingRow).join('')}
          <div class="setting-row">
            <div class="setting-info">
              <div class="setting-label-row">
                <span class="setting-label">${tx('NVIDIA Driver Shader Profile')}</span>
              </div>
              <p class="setting-desc">${tx('Changes NVIDIA driver settings. May ask for administrator approval.')}</p>
            </div>
            <div class="setting-control-cell">
              <button type="button" class="btn sm" data-process="profile">${icons.spark}<span>${tx('Apply NV Profile')}</span></button>
            </div>
          </div>
        </div>
      </div>`
    updateChrome()
    return
  }

  // Advanced tab: search bar + Engine Tuning + Overrides + Untested 65 engine fields
  const words = search.toLowerCase().trim().split(/\s+/).filter(Boolean)
  const matches = (...parts: string[]): boolean => {
    if (!words.length) return true
    const hay = parts.map(part => `${part} ${t(part)}`).join(' ').toLowerCase()
    return words.every(w => hay.includes(w))
  }

  const filterKeys = (keys: string[], groupLabel: string, searchAliases: string): string =>
    keys
      .map(key => {
        const def = definitions.get(key)
        if (def && matches(groupLabel, searchAliases, key, def.label, def.description, friendlyDescriptions[key] ?? '', ...(segmentedTitleControls[key] ?? []).map(item => item.label), ...def.choices, ...def.choices.map(formatChoiceLabel))) {
          return renderTitleSettingRow(def)
        }
        const lf = launchFields.find(f => f.key === key)
        const choices = lf?.choices?.map(c => c[1]) ?? []
        if (lf && matches(groupLabel, searchAliases, key, lf.label, lf.description, ...choices)) {
          return renderLaunchFieldRow(lf)
        }
        return ''
      })
      .join('')

  const engineHtml = filterKeys(advancedEngineFields, 'Engine & Performance Tuning', 'engine performance tuning')
  const overridesHtml =
    filterKeys(advancedOverrideFields, 'Overrides & Entitlements', 'overrides entitlements mfg unlocker') +
    (matches('shader replacements folder override', 'shaderReplace', t('Shader Replacements Folder')) ? renderPathSettingRow('shaderReplace') : '')

  const advancedDefs = [...definitions.values()].filter(def => def.advanced)
  let untestedCount = 0
  const untestedGroupsHtml = advancedGroups
    .map(group => {
      const defs = advancedDefs.filter(
        def =>
          advancedGroup(def) === group &&
          matches('Untested Title Graphics', 'untested engine graphics', group, def.key, def.label, def.description, ...def.choices, ...def.choices.map(formatChoiceLabel)),
      )
      if (!defs.length) return ''
      untestedCount += defs.length
      return `<div class="adv-group-title">${tx(group)} · ${defs.length}</div>
        <div class="flat-rows inset">${defs.map(renderTitleSettingRow).join('')}</div>`
    })
    .join('')

  let sections = ''
  if (engineHtml) {
    sections += `
      <div class="adv-section">
        <h3 class="adv-section-title">${tx('DLSS and performance')}</h3>
        <div class="flat-rows">${engineHtml}</div>
      </div>`
  }
  if (overridesHtml) {
    sections += `
      <div class="adv-section">
        <h3 class="adv-section-title">${tx('Overrides & Entitlements')}</h3>
        <div class="flat-rows">${overridesHtml}</div>
      </div>`
  }
  if (untestedGroupsHtml) {
    const isOpen = words.length > 0 || untestedOpen
    sections += `
      <details class="card adv-disclosure" id="advanced-disclosure"${isOpen ? ' open' : ''}>
        <summary>
          <span class="card-head-left">
            <span class="card-title">${tx('Experimental graphics')}</span>
            <span class="card-subtitle">${tx('{0} raw engine settings · host effect untested', untestedCount)}</span>
          </span>
          <span class="chevron">${icons.chevron}</span>
        </summary>
        ${untestedGroupsHtml}
      </details>`
  }

  host.innerHTML = `
    <div class="adv-search-row">
      <div class="search-wrap">
        <span class="search-icon">${icons.search}</span>
        <input type="text" class="input" id="setting-search" value="${esc(search)}"
          placeholder="${tx('Filter advanced & engine settings…')}" autocomplete="off" spellcheck="false" aria-label="${tx('Filter advanced settings')}">
        <button type="button" class="search-clear" id="search-clear" data-action="clear-search" aria-label="${tx('Clear search')}"${search ? '' : ' hidden'}>${icons.close}</button>
      </div>
      <button type="button" class="btn sm ghost" data-action="reload-settings" title="${tx('Reload settings.ini from disk')}">
        ${icons.refresh}<span>${tx('Reload INI')}</span>
      </button>
    </div>
    ${sections || `<div class="empty-state">${tx('No advanced settings match “{0}”.', search.trim())}</div>`}`
}

function renderSettings(): string {
  return `
    <div class="settings-shell">
      <div class="tabs-row">
        <div class="underline-tabs" role="tablist" aria-label="${tx('Settings categories')}">
          ${settingsTabs
            .map(
              item => `<button type="button" class="underline-tab" role="tab" data-settings-tab="${item.id}" aria-selected="${settingsTab === item.id}">${esc(t(item.label))}</button>`,
            )
            .join('')}
        </div>
        <div class="settings-header-right">
          <span class="sync-pill" id="settings-sync-pill"><span class="dot ok"></span><span>${esc(t('Auto-saved'))}</span></span>
          <button type="button" class="link-btn quiet" id="reset-tab-btn" data-action="reset-tab">
            ${icons.revert}<span>${esc(t('Reset tab'))}</span>
          </button>
        </div>
      </div>
      <div class="settings-content" id="settings-content"></div>
    </div>`
}

function syncSliderInPlace(key: string): void {
  const current = settingValue(key)
  const slider = document.querySelector<HTMLInputElement>(`input[data-slider="${CSS.escape(key)}"]`)
  if (!slider) return
  const sl = formatSliderReadout(key, current)
  slider.value = String(sl.index)
  slider.style.setProperty('--fill', `${sl.pct}%`)
  slider.classList.toggle('is-default', sl.isDefault)
  const readout = el('slider-readout-' + key)
  if (readout) {
    readout.textContent = sl.text
    readout.classList.toggle('is-default', sl.isDefault)
  }
  const row = slider.closest<HTMLElement>('.setting-row')
  if (row) row.classList.toggle('is-modified', isTitleModified(key))
}

function refreshSettingsViewPreservingFocus(): void {
  if (tab === 'Play') {
    updateQuickGraphics()
    return
  }
  if (tab !== 'Settings') return
  const activeEl = document.activeElement
  const activeKey =
    activeEl instanceof HTMLElement
      ? activeEl.id || activeEl.dataset.segKey || activeEl.dataset.option || activeEl.dataset.setting
      : undefined
  const activeSegVal = activeEl instanceof HTMLElement ? activeEl.dataset.segValue : undefined
  drawSettingsTabContent()
  if (activeKey) {
    const nextFocus = activeSegVal
      ? document.querySelector<HTMLElement>(
          `button[data-seg-key="${CSS.escape(activeKey)}"][data-seg-value="${CSS.escape(activeSegVal)}"]`,
        )
      : el(activeKey)
    nextFocus?.focus({ preventScroll: true })
  }
}

/* ============================================================================
 * RUNTIMES VIEW
 * ============================================================================ */

function runtimeFolderFor(pkg: Package): string {
  const root = larpRootDir()
  if (!root) return ''
  return pkg.folder ? `${root}\\${pkg.folder}` : root
}

function renderRuntimeBadgeHtml(status: string): string {
  if (status === 'Verified') return `${icons.shieldCheck}<span>${tx('SHA-256 Verified')}</span>`
  if (status === 'Downloading') return `<span class="dot live"></span><span>${tx('Downloading')}</span>`
  if (status === 'Installed') return `<span class="dot warn"></span><span>${tx('Hash Mismatch')}</span>`
  return `<span class="dot hollow"></span><span>${tx('Missing')}</span>`
}

function renderMods(): string {
  const busy = Boolean(process?.active)
  const total = modsStatus.entries.length
  const listHtml = total
    ? modsStatus.entries
        .map(entry => {
          const dotCls = entry.enabled ? 'ok' : 'hollow'
          const badgeText = entry.enabled ? t('Enabled') : t('Disabled')
          const actionLabel = entry.enabled ? t('Disable') : t('Enable')
          const nhTag = entry.isNighthawk
            ? `<span class="runtime-tag is-accent">${tx('NightHAWK')}</span>`
            : ''
          return `
            <article class="runtime-row">
              <div class="runtime-info">
                <div class="runtime-title-line">
                  <span class="dot ${dotCls}"></span>
                  <h2 class="runtime-title">${esc(entry.name)}</h2>
                  ${nhTag}
                  <span class="runtime-folder-tag">${esc(formatBytes(entry.sizeBytes))}</span>
                </div>
                <p class="runtime-detail">${esc(entry.fileName)}</p>
              </div>
              <div class="runtime-actions">
                <span class="verify-badge" data-status="${entry.enabled ? 'Verified' : 'Missing'}">${esc(badgeText)}</span>
                <button type="button" class="btn sm ${entry.enabled ? '' : 'primary'}" data-toggle-mod="${esc(entry.fileName)}" ${busy ? 'disabled' : ''}>
                  <span>${esc(actionLabel)}</span>
                </button>
              </div>
            </article>`
        })
        .join('')
    : `<div class="empty-state">${tx('No mods installed yet. Drop .dll or .asi files into the mods folder.')}</div>`

  const nhBanner = modsStatus.hasNighthawk
    ? `<span class="hero-chip is-accent"><span class="dot ok"></span><span>${tx('NightHAWK READY')}</span></span>`
    : ''

  return `
    <div class="runtimes-stack">
      <section class="runtimes-header-bar">
        <div class="runtimes-summary">
          <div class="runtimes-summary-top">
            <h2 class="runtimes-summary-title">${tx('Mods')}</h2>
            ${nhBanner}
          </div>
          <p class="runtimes-summary-sub">${
            modsStatus.dir
              ? esc(modsStatus.dir)
              : tx('Manage .dll and .asi mods in your mods folder')
          }</p>
        </div>
        <div class="runtimes-header-actions">
          <button type="button" class="btn sm" data-action="refresh-mods">
            ${icons.refresh}<span>${tx('Refresh')}</span>
          </button>
          <button type="button" class="btn sm" data-open-quick="root">
            ${icons.folder}<span>${tx('Open DAIRI Folder')}</span>
          </button>
          <button type="button" class="btn sm primary" data-action="open-mods-folder">
            ${icons.folder}<span>${tx('Open mods folder')}</span>
          </button>
        </div>
      </section>
      ${renderModConflictsBanner(true)}
      <section class="runtime-list" aria-label="${tx('Mods')}">
        ${listHtml}
      </section>
    </div>`
}

function renderRuntimes(): string {
  const root = larpRootDir()
  const missingCount = packages.filter(p => p.status === 'Missing').length
  const verifiedCount = packages.filter(p => p.status === 'Verified').length
  const canInstallAll = missingCount > 0 && !!config.paths.larpExe

  const listHtml = packages.length
    ? packages
        .map(pkg => {
          const isDownloading = runtimeBusy && runtimeProgress?.id === pkg.id
          const status = isDownloading ? 'Downloading' : pkg.status
          const installLabel = pkg.status === 'Installed' ? t('Repair') : t('Install')
          const highlight = runtimeHighlights[pkg.id]
          const folderDisp = pkg.folder ? `${pkg.folder}\\` : '.\\'
          const dotCls =
            status === 'Verified'
              ? 'ok'
              : status === 'Downloading'
                ? 'live'
                : status === 'Installed'
                  ? 'warn'
                  : 'hollow'
          const missingNote = pkg.missing.length ? t('Missing: {0}', pkg.missing.join(', ')) : ''
          const mismatchNote = pkg.mismatched.length ? t('SHA-256 differs: {0}', pkg.mismatched.join(', ')) : ''

          return `
            <article class="runtime-row">
              <div class="runtime-info">
                <div class="runtime-title-line">
                  <span class="dot ${dotCls}" id="rt-dot-${esc(pkg.id)}"></span>
                  <h2 class="runtime-title">${tx(pkg.title)}</h2>
                  ${highlight ? `<span class="runtime-tag">${tx(highlight)}</span>` : ''}
                  <span class="runtime-folder-tag">${esc(folderDisp)}</span>
                </div>
                <p class="runtime-detail">${tx(pkg.detail)}</p>
                ${missingNote ? `<p class="runtime-files-note">${esc(missingNote)}</p>` : ''}
                ${mismatchNote ? `<p class="runtime-files-note">${esc(mismatchNote)}</p>` : ''}
              </div>
              <div class="runtime-actions">
                <span class="verify-badge" id="badge-${esc(pkg.id)}" data-status="${esc(status)}">${renderRuntimeBadgeHtml(status)}</span>
                ${
                  pkg.status !== 'Verified'
                    ? `<button type="button" class="btn sm primary" data-runtime="${esc(pkg.id)}" data-unavailable="${!config.paths.larpExe}">${icons.download}<span>${installLabel}</span></button>`
                    : ''
                }
                <button type="button" class="btn sm" data-runtime="import" data-package="${esc(pkg.id)}" data-unavailable="${!config.paths.larpExe}" title="${tx('Import local verified files')}">
                  ${icons.upload}<span>${tx('Import')}</span>
                </button>
                <button type="button" class="btn sm ghost" data-open-runtime-folder="${esc(pkg.id)}" ${!root ? 'disabled' : ''} title="${tx('Open {0}', runtimeFolderFor(pkg) || t('runtime folder'))}">
                  ${icons.folder}<span>${tx('Folder')}</span>
                </button>
              </div>
              <div class="runtime-progress-slot" id="progress-${esc(pkg.id)}" hidden>
                <div class="runtime-progress-meta">
                  <span id="progress-label-${esc(pkg.id)}"></span>
                  <span id="progress-pct-${esc(pkg.id)}"></span>
                </div>
                <div class="progress-track indeterminate" id="progress-track-${esc(pkg.id)}">
                  <div class="progress-fill" id="progress-fill-${esc(pkg.id)}"></div>
                </div>
              </div>
            </article>`
        })
        .join('')
    : `<div class="empty-state">${runtimeLoading ? t('Verifying local runtime SHA-256 digests…') : t('Configure dairi.exe first to inspect runtimes.')}</div>`

  return `
    <div class="runtimes-stack">
      <section class="runtimes-header-bar">
        <div class="runtimes-summary">
          <div class="runtimes-summary-top">
            <span class="card-title">${tx('Verified Runtimes & MFG-Unlocker')}</span>
            <span class="readiness-pill">
              <span class="dot ${verifiedCount === packages.length && packages.length > 0 ? 'ok' : 'warn'}"></span>
              <span>${tx('{0}/{1} Verified', verifiedCount, packages.length || 8)}</span>
            </span>
          </div>
          <div class="runtimes-dir">
            <span class="runtimes-dir-text" title="${esc(root || t('Not configured'))}">${esc(root || t('Configure dairi.exe to set runtime directory'))}</span>
            ${root ? `<button type="button" class="btn sm icon-only ghost" data-action="copy-runtime-dir" title="${tx('Copy runtime folder path')}" aria-label="${tx('Copy runtime folder path')}">${icons.copy}</button>` : ''}
          </div>
        </div>
        <div class="runtimes-top-actions">
          <button type="button" class="btn sm" data-action="refresh-runtimes"${runtimeLoading ? ' disabled' : ''}>
            ${icons.refresh}<span>${tx('Recheck')}</span>
          </button>
          <button type="button" class="btn sm" data-open-runtime-folder="" ${!root ? 'disabled' : ''}>
            ${icons.folder}<span>${tx('Open Folder')}</span>
          </button>
          <button type="button" class="btn primary" data-runtime="all" data-unavailable="${!canInstallAll}">
            ${icons.download}<span>${missingCount > 0 ? t('Install All Missing ({0})', missingCount) : t('All Runtimes Verified')}</span>
          </button>
        </div>
      </section>

      <section class="card" id="runtime-list" aria-label="${tx('Runtime packages')}">
        ${listHtml}
      </section>
    </div>`
}

function drawRuntimeProgress(): void {
  for (const pkg of packages) {
    const slot = el('progress-' + pkg.id)
    const badge = el('badge-' + pkg.id)
    const dot = el('rt-dot-' + pkg.id)
    if (!slot || !badge) continue

    const update = runtimeProgress
    if (runtimeBusy && update?.id === pkg.id) {
      slot.hidden = false
      badge.dataset.status = 'Downloading'
      badge.innerHTML = renderRuntimeBadgeHtml('Downloading')
      if (dot) dot.className = 'dot live'

      const labelEl = el('progress-label-' + pkg.id)
      const pctEl = el('progress-pct-' + pkg.id)
      const track = el('progress-track-' + pkg.id)
      const fill = el('progress-fill-' + pkg.id)

      const sizeText = update.total
        ? `${formatBytes(update.bytes)} / ${formatBytes(update.total)}`
        : update.bytes > 0
          ? formatBytes(update.bytes)
          : ''
      const message = backendText(update.message)
      if (labelEl) labelEl.textContent = sizeText ? `${message} · ${sizeText}` : message

      const hasTotal = update.total != null && update.total > 0
      const pct = hasTotal ? Math.min(100, Math.round((Math.min(update.bytes, update.total!) / update.total!) * 100)) : null
      if (pctEl) pctEl.textContent = pct != null ? `${pct}%` : '…'
      if (track && fill) {
        track.classList.toggle('indeterminate', !hasTotal)
        fill.style.width = pct != null ? `${pct}%` : '34%'
      }
    } else {
      slot.hidden = true
      badge.dataset.status = pkg.status
      badge.innerHTML = renderRuntimeBadgeHtml(pkg.status)
      if (dot) {
        dot.className = 'dot ' + (pkg.status === 'Verified' ? 'ok' : pkg.status === 'Installed' ? 'warn' : 'hollow')
      }
    }
  }
}

/* ============================================================================
 * CONSOLE VIEW
 * ============================================================================ */

function filteredLogs(): StoredLogLine[] {
  if (logFilter === 'all') return logLines
  return logLines.filter(line => line.category === logFilter)
}

function logFilterCounts(): { all: number; game: number; shaders: number } {
  let game = 0
  let shaders = 0
  for (const line of logLines) {
    if (line.category === 'shaders') shaders++
    else game++
  }
  return { all: logLines.length, game, shaders }
}

function formatPlainLog(line: StoredLogLine): string {
  return `[${line.timestamp}] [${line.source}] ${line.text}\n`
}

function createLogRowElement(line: StoredLogLine): HTMLDivElement {
  const row = document.createElement('div')
  row.className = 'log-row'
  row.dataset.source = line.source

  const time = document.createElement('span')
  time.className = 'log-time'
  time.textContent = line.timestamp

  const src = document.createElement('span')
  src.className = 'log-src'
  src.textContent = line.source === 'stdout' ? 'OUT' : line.source === 'stderr' ? 'ERR' : 'SYS'

  const msg = document.createElement('span')
  msg.className = 'log-msg'
  msg.textContent = line.text

  row.append(time, src, msg)
  return row
}

function updateConsoleFilterCounts(): void {
  const counts = logFilterCounts()
  const cAll = el('log-count-all')
  const cGame = el('log-count-game')
  const cShaders = el('log-count-shaders')
  if (cAll) cAll.textContent = String(counts.all)
  if (cGame) cGame.textContent = String(counts.game)
  if (cShaders) cShaders.textContent = String(counts.shaders)
  if (tab === 'Console') {
    const meta = el('topbar-meta')
    if (meta) meta.textContent = getTopbarSubtitle()
  }
}

function renderConsole(): string {
  const counts = logFilterCounts()
  return `
    <div class="console-shell">
      ${renderSessionAnalysisSection(true)}
      ${benchmarkHistory.runs.length ? renderBenchmarkSection(true) : ''}
      <div class="console-toolbar">
        <div class="pill-bar" role="group" aria-label="${tx('Console output filter')}">
          <button type="button" class="filter-pill" data-log-filter="all" aria-pressed="${logFilter === 'all'}">
            <span>${tx('All')}</span><span class="filter-pill-count" id="log-count-all">${counts.all}</span>
          </button>
          <button type="button" class="filter-pill" data-log-filter="game" aria-pressed="${logFilter === 'game'}">
            <span>${tx('Game')}</span><span class="filter-pill-count" id="log-count-game">${counts.game}</span>
          </button>
          <button type="button" class="filter-pill" data-log-filter="shaders" aria-pressed="${logFilter === 'shaders'}">
            <span>${tx('Shaders')}</span><span class="filter-pill-count" id="log-count-shaders">${counts.shaders}</span>
          </button>
        </div>
        <div class="console-actions">
          <button type="button" class="filter-pill" id="toggle-autoscroll" data-action="toggle-autoscroll" aria-pressed="${autoScroll}">
            <span>${tx('Auto-scroll')}</span>
          </button>
          <button type="button" class="btn sm" id="copy-logs-btn" data-action="copy-logs">${icons.copy}<span>${tx('Copy')}</span></button>
          <button type="button" class="btn sm" data-action="clear-logs">${tx('Clear')}</button>
          <button type="button" class="btn sm" data-action="open-logs">${icons.folder}<span>${tx('Open Logs Folder')}</span></button>
        </div>
      </div>
      <div class="console-surface">
        <div class="console-output" id="log-console" role="log" aria-label="${tx('Process output')}" tabindex="0"></div>
        <button type="button" class="btn sm primary jump-latest" id="jump-latest" data-action="jump-latest" hidden>${tx('Jump to latest')}</button>
      </div>
    </div>`
}

function appendConsoleLines(lines: StoredLogLine[], reset = false): void {
  const output = el('log-console')
  if (!output) return

  const matching = logFilter === 'all' ? lines : lines.filter(l => l.category === logFilter)

  if (reset) {
    output.replaceChildren()
    if (!matching.length) {
      output.innerHTML = `<div class="console-empty">${tx('No logs yet. Start the game or prepare shaders.')}</div>`
      return
    }
  } else {
    if (!matching.length) return
    const empty = output.querySelector('.console-empty')
    if (empty) empty.remove()
  }

  const fragment = document.createDocumentFragment()
  for (const line of matching) fragment.append(createLogRowElement(line))
  output.append(fragment)

  while (output.childElementCount > MAX_LOG_LINES) {
    output.firstElementChild?.remove()
  }

  if (autoScroll) {
    output.scrollTop = output.scrollHeight
    const jump = el('jump-latest')
    if (jump) jump.hidden = true
  }
}

/* ============================================================================
 * PALETTE STUDIO (Slide-over Drawer)
 * ============================================================================ */

function setPaletteOpen(next: boolean): void {
  paletteOpen = next
  const drawer = el('palette-drawer')
  const backdrop = el('drawer-backdrop')
  const trigger = el('palette-trigger')
  if (drawer) {
    drawer.classList.toggle('open', next)
    drawer.setAttribute('aria-hidden', String(!next))
  }
  if (backdrop) backdrop.classList.toggle('open', next)
  if (trigger) trigger.setAttribute('aria-expanded', String(next))

  if (next) {
    drawPaletteDrawer()
    window.setTimeout(() => {
      drawer?.querySelector<HTMLElement>('button, input')?.focus()
    }, 50)
  } else {
    trigger?.focus()
  }
}

function drawPaletteDrawer(): void {
  const body = el('palette-drawer-body')
  const resetBtn = el<HTMLButtonElement>('palette-reset-btn')
  if (!body) return

  const activePreset = detectActivePreset(config.theme)
  const custom = hasCustomTokenOverrides(config.theme)
  const resolved = resolveEffectiveTokens(config.theme)

  const presetsHtml = PALETTE_PRESETS.map(preset => {
    const isPressed = preset.id === activePreset && !custom
    return `
      <button type="button" class="preset-card" data-preset="${preset.id}" aria-pressed="${isPressed}">
        <span class="preset-card-left">
          <span class="preset-chip" aria-hidden="true">
            <span style="background:${preset.tokens.bg}"></span>
            <span style="background:${preset.tokens.surface}"></span>
            <span style="background:${preset.tokens.accent}"></span>
          </span>
          <span>
            <span class="preset-name">${tx(preset.name)}</span><br>
            <span class="preset-tagline">${tx(preset.tagline)}</span>
          </span>
        </span>
        <span class="preset-check">${icons.check}</span>
      </button>`
  }).join('')

  const coreHtml = CORE_TOKEN_KEYS.map(key => {
    const meta = THEME_TOKENS.find(t => t.key === key)!
    const val = resolved[key]
    return `
      <div class="swatch-field">
        <span class="swatch-field-label">${tx(meta.label)}</span>
        <div class="swatch-input-row">
          <input type="color" class="swatch-picker" data-swatch-picker="${key}" value="${val}" aria-label="${tx('{0} color picker', t(meta.label))}">
          <input type="text" class="swatch-hex" data-swatch-hex="${key}" value="${val}" maxlength="7" spellcheck="false" aria-label="${tx('{0} hex', t(meta.label))}">
        </div>
      </div>`
  }).join('')

  const allTokensHtml = THEME_TOKENS.map(meta => {
    const val = resolved[meta.key]
    return `
      <div class="token-row">
        <span class="token-row-label" title="--${meta.key}">${tx(meta.label)}</span>
        <input type="color" class="swatch-picker" data-swatch-picker="${meta.key}" value="${val}" aria-label="${tx('{0} picker', t(meta.label))}">
        <input type="text" class="swatch-hex" data-swatch-hex="${meta.key}" value="${val}" maxlength="7" spellcheck="false" aria-label="${tx('{0} hex', t(meta.label))}">
      </div>`
  }).join('')

  body.innerHTML = `
    <div>
      <div class="drawer-section-label">${tx('Color Presets')}</div>
      <div class="preset-list">${presetsHtml}</div>
    </div>
    <div>
      <div class="drawer-section-label">${tx('Quick Swatches')}</div>
      <div class="swatch-grid">${coreHtml}</div>
    </div>
    <details class="tokens-disclosure" id="palette-tokens-disclosure"${tokensOpen ? ' open' : ''}>
      <summary>
        <span>${tx('All 14 CSS Tokens')}</span>
        <span class="chevron">${icons.chevron}</span>
      </summary>
      <div class="token-list">${allTokensHtml}</div>
    </details>`

  if (resetBtn) {
    resetBtn.textContent = custom ? t('Reset Overrides') : t('Reset Default')
    resetBtn.disabled = !custom && activePreset === 'crimson-carbon'
  }
}

function applyTokenColorChange(tokenKey: string, hexValue: string, fromCoreAccent = false): void {
  const normalized = normalizeHex(hexValue)
  if (!isValidHex(normalized)) return

  if (detectActivePreset(config.theme) === 'ink') {
    const inkTokens = getPreset('ink').tokens
    config.theme.colors = { ...inkTokens, ...config.theme.colors }
  }

  config.theme.colors[tokenKey] = normalized

  if (fromCoreAccent && tokenKey === 'accent') {
    const autoInk = contrastInkForHex(normalized)
    config.theme.colors['accent-fg'] = autoInk
    for (const input of document.querySelectorAll<HTMLInputElement>(
      `[data-swatch-picker="accent-fg"], [data-swatch-hex="accent-fg"]`,
    )) {
      input.value = autoInk
      input.removeAttribute('aria-invalid')
    }
  }

  for (const input of document.querySelectorAll<HTMLInputElement>(
    `[data-swatch-picker="${CSS.escape(tokenKey)}"], [data-swatch-hex="${CSS.escape(tokenKey)}"]`,
  )) {
    if (document.activeElement !== input) input.value = normalized
    input.removeAttribute('aria-invalid')
  }

  applyThemeToDocument(config.theme)
  updatePaletteTrigger()

  const activePreset = detectActivePreset(config.theme)
  const custom = hasCustomTokenOverrides(config.theme)
  for (const btn of document.querySelectorAll<HTMLButtonElement>('.preset-card[data-preset]')) {
    btn.setAttribute('aria-pressed', String(btn.dataset.preset === activePreset && !custom))
  }
  const resetBtn = el<HTMLButtonElement>('palette-reset-btn')
  if (resetBtn) {
    resetBtn.textContent = custom ? t('Reset Overrides') : t('Reset Default')
    resetBtn.disabled = !custom && activePreset === 'crimson-carbon'
  }

  scheduleColorSave()
}

/* ============================================================================
 * Main View Renderer
 * ============================================================================ */

function renderPane(): void {
  const canvas = el('canvas')
  const pane = el('pane')
  if (!canvas || !pane) return

  canvas.classList.toggle('is-console', tab === 'Console')
  pane.setAttribute('aria-labelledby', 'tab-' + tab)

  switch (tab) {
    case 'Play':
      pane.innerHTML = renderPlay()
      break
    case 'Setup':
      pane.innerHTML = renderSetup()
      break
    case 'Settings':
      pane.innerHTML = renderSettings()
      drawSettingsTabContent()
      break
    case 'Mods':
      pane.innerHTML = renderMods()
      break
    case 'Runtimes':
      pane.innerHTML = renderRuntimes()
      drawRuntimeProgress()
      break
    case 'Console':
      pane.innerHTML = renderConsole()
      appendConsoleLines(logLines, true)
      wireConsoleScroll()
      break
  }

  syncHeroBackdrop()
  renderCrashDoctor()
  updateChrome()
}

function wireConsoleScroll(): void {
  const output = el('log-console')
  if (!output) return
  output.addEventListener('scroll', () => {
    const atBottom = output.scrollHeight - output.scrollTop - output.clientHeight < 36
    const jump = el('jump-latest')
    if (!atBottom && autoScroll) {
      autoScroll = false
      const btn = el('toggle-autoscroll')
      if (btn) btn.setAttribute('aria-pressed', 'false')
      if (jump) jump.hidden = false
    } else if (atBottom && !autoScroll) {
      if (jump) jump.hidden = true
    }
  })
}

/* ============================================================================
 * Backend Data Sync & IPC Actions
 * ============================================================================ */

async function refreshReady(): Promise<void> {
  const allKeys: (keyof Paths)[] = ['gameDir', 'larpExe', 'dataDir', 'cacheDir', 'bindings', 'shaderReplace']
  const requiredKeys: (keyof Paths)[] = ['gameDir', 'larpExe', 'dataDir', 'cacheDir']
  const snapshot = allKeys.map(k => config.paths[k])

  const results = await Promise.allSettled(
    allKeys.map((key, i) => invoke<void>('check_path', { key, path: snapshot[i] })),
  )

  if (allKeys.some((k, i) => config.paths[k] !== snapshot[i])) return

  const wasReady = ready
  allKeys.forEach((key, i) => {
    const field = pathFields.find(f => f.key === key)!
    const raw = snapshot[i]
    const res = results[i]
    if (res.status === 'fulfilled') {
      if (field.optional && !raw) {
        pathStates[key] = { state: 'optional', detail: key === 'shaderReplace' ? 'Auto' : 'Optional' }
      } else {
        pathStates[key] = { state: 'ok', detail: field.optional ? 'Active' : 'Ready' }
      }
    } else {
      const reason = String(res.reason ?? 'Invalid path')
      pathStates[key] = {
        state: raw ? 'error' : 'missing',
        detail: raw ? reason : 'Not set',
      }
    }
  })

  ready = requiredKeys.every(k => pathStates[k].state === 'ok')
  if (tab === 'Play' && (wasReady !== ready || !ready)) {
    renderPane()
  } else if (tab === 'Play') {
    updateFactsBar()
    updateChrome()
  } else if (tab === 'Settings' && (settingsTab === 'game' || settingsTab === 'advanced')) {
    drawSettingsTabContent()
    updateChrome()
  } else {
    updateChrome()
  }
}

async function refreshSettings(report = false): Promise<void> {
  if (savingCount > 0 || Object.keys(pendingSettingWrites).length > 0 || !config.paths.dataDir) return
  const request = ++settingsRequest
  try {
    const snapshot = await invoke<Values>('load_settings', { dataDir: config.paths.dataDir })
    if (request !== settingsRequest) return
    const changed = JSON.stringify(snapshot) !== JSON.stringify(values)
    values = snapshot
    if (changed) {
      if (tab === 'Play') updateQuickGraphics()
      else if (tab === 'Settings') refreshSettingsViewPreservingFocus()
    }
    if (report) setNotice(t('Reloaded settings.ini from disk.'))
  } catch (error) {
    if (report && request === settingsRequest) setNotice(error, true)
  }
}

async function changePath(key: keyof Paths | 'mfgUnlocker', value: string): Promise<void> {
  const previous = key === 'mfgUnlocker' ? config.launch.mfgUnlocker : config.paths[key]
  if (value === previous) return
  const input = el<HTMLInputElement>('path-' + key)
  try {
    await invoke<void>('check_path', { key, path: value })
    if (key === 'dataDir') await flushSettingWrites()
    if (key === 'mfgUnlocker') config.launch.mfgUnlocker = value
    else config.paths[key] = value
    if (input) input.value = input.title = value
    setNotice()
    await saveConfig(key === 'mfgUnlocker' ? t('Custom MFG DLL') : pathFields.find(f => f.key === key)?.label)

    if (key === 'dataDir') {
      settingsRequest++
      values = {}
      await refreshSettings()
      if (previous) {
        setNotice(t('Data folder changed. Existing saves in "{0}" were not moved — use PC Setup → Import Saves if you want to copy them here.', previous))
      }
    }
    if (key === 'bindings' || key === 'gameDir') {
      bindingsState = undefined
      await refreshBindings()
    }
    if (key === 'larpExe') {
      packages = []
      runtimesChecked = false
      runtimeRequest++
      void refreshRuntimes(tab === 'Runtimes')
    }
    if (tab === 'Settings') drawSettingsTabContent()
    await refreshReady()
  } catch (error) {
    if (input && (key === 'mfgUnlocker' ? config.launch.mfgUnlocker : config.paths[key]) === previous) {
      input.value = previous
    }
    setNotice(error, true)
  }
}

async function pickPath(key: keyof Paths | 'mfgUnlocker'): Promise<void> {
  const field = pathFields.find(f => f.key === key)
  const ext = key === 'mfgUnlocker' ? 'dll' : field?.ext
  const current = key === 'mfgUnlocker' ? config.launch.mfgUnlocker : config.paths[key]
  const chosen = await open({
    title: t('Select {0}', t(field?.label ?? 'MFG-Unlocker DLL')),
    directory: !ext,
    multiple: false,
    defaultPath: current || undefined,
    filters: ext ? [{ name: t('{0} files', ext.toUpperCase()), extensions: [ext] }] : undefined,
  })
  if (typeof chosen === 'string') await changePath(key, chosen)
}

async function launchProcess(kind: ProcessKind, safeMode = false): Promise<void> {
  if (isBusyProcess() || runtimeBusy) return
  if (kind === 'play' && !ready) return
  starting = true
  resetLiveMetrics(kind)
  updateChrome()
  setNotice()

  try {
    await flushSettingWrites()
    await Promise.all([configQueue, settingsQueue])
    await invoke<void>('start_process', { config, kind, changes: {}, safeMode })
  } catch (error) {
    telemetry.startedAt = null
    setNotice(error, true)
  } finally {
    starting = false
    updateChrome()
  }
}

async function stopProcess(): Promise<void> {
  if (stopping || !process?.active) return
  stopping = true
  updateChrome()
  try {
    await invoke<void>('stop_process')
  } catch (error) {
    stopping = false
    setNotice(error, true)
    updateChrome()
  }
}

async function refreshRuntimes(rerender = true): Promise<void> {
  const request = ++runtimeRequest
  runtimeLoading = true
  if (rerender && tab === 'Runtimes') renderPane()
  try {
    const next = await invoke<Package[]>('runtime_status', { larpExe: config.paths.larpExe })
    if (request === runtimeRequest) {
      packages = next
      runtimesChecked = true
    }
  } catch (error) {
    if (request === runtimeRequest && rerender) setNotice(error, true)
  } finally {
    if (request === runtimeRequest) {
      runtimeLoading = false
      if (tab === 'Runtimes') renderPane()
      else if (tab === 'Play') {
        updateQuickGraphics()
        updateFactsBar()
      } else if (tab === 'Settings' && settingsTab === 'upscaling') {
        drawSettingsTabContent()
        updateChrome()
      } else {
        updateChrome()
      }
    }
  }
}

async function installRuntimeIds(ids: string[]): Promise<void> {
  if (runtimeBusy || isBusyProcess() || !config.paths.larpExe || !ids.length) return
  runtimeBusy = true
  runtimeRequest++
  runtimeLoading = false
  setNotice()
  updateChrome()

  try {
    const larpExe = config.paths.larpExe
    for (const id of ids) {
      runtimeProgress = { id, message: t('Installing {0}…', id), bytes: 0, total: null }
      updateChrome()
      drawRuntimeProgress()
      packages = await invoke<Package[]>('install_runtimes', { larpExe, id })
    }
    runtimesChecked = true
    setNotice(t('Installed and verified DLSS Frame Gen + MFG-Unlocker runtimes.'))
  } catch (error) {
    setNotice(error, true)
    await refreshRuntimes(false)
  } finally {
    runtimeBusy = false
    runtimeProgress = undefined
    if (tab === 'Runtimes') renderPane()
    else if (tab === 'Play') {
      updateQuickGraphics()
      updateFactsBar()
    } else if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      updateChrome()
    }
  }
}

async function runRuntimeAction(act: string, id?: string): Promise<void> {
  if (runtimeBusy || isBusyProcess() || !config.paths.larpExe) return
  let files: string[] = []
  if (act === 'import') {
    const selection = await open({
      title: t('Import runtime files'),
      multiple: true,
      filters: [{ name: t('Runtime files'), extensions: ['dll', 'zip', 'nupkg', 'txt'] }],
    })
    files = Array.isArray(selection) ? selection : selection ? [selection] : []
    if (!files.length || runtimeBusy || isBusyProcess()) return
  }

  runtimeBusy = true
  runtimeRequest++
  runtimeLoading = false
  runtimeProgress = {
    id: id ?? (act === 'all' ? '' : act),
    message: 'Preparing…',
    bytes: 0,
    total: null,
  }
  updateChrome()
  drawRuntimeProgress()
  setNotice()

  try {
    const larpExe = config.paths.larpExe
    packages =
      act === 'import'
        ? await invoke<Package[]>('import_runtime', { larpExe, id, files })
        : await invoke<Package[]>('install_runtimes', { larpExe, id: act === 'all' ? null : act })
    runtimesChecked = true
    setNotice(act === 'import' ? t('Verified and imported runtime files.') : t('Runtime installation complete.'))
  } catch (error) {
    setNotice(error, true)
    await refreshRuntimes(false)
  } finally {
    runtimeBusy = false
    runtimeProgress = undefined
    if (tab === 'Runtimes') renderPane()
    else if (tab === 'Play') {
      updateQuickGraphics()
      updateFactsBar()
    } else if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      updateChrome()
    }
  }
}

async function openRuntimeFolderDialog(pkgId: string): Promise<void> {
  const root = larpRootDir()
  if (!root) return
  const pkg = packages.find(p => p.id === pkgId)
  const targetDir = pkg && pkg.status !== 'Missing' && pkg.folder ? `${root}\\${pkg.folder}` : root
  try {
    await open({
      title: pkg ? `${t(pkg.title)} — ${targetDir}` : t('Runtime Directory — {0}', root),
      directory: true,
      multiple: false,
      defaultPath: targetDir,
    })
  } catch {
    await open({
      title: t('Runtime Directory — {0}', root),
      directory: true,
      multiple: false,
      defaultPath: root,
    })
  }
}

/* ============================================================================
 * Settings Mutation & Presets
 * ============================================================================ */

function setLaunchOptionValue(key: keyof LaunchOptions, value: string | boolean | number | null): void {
  Object.assign(config.launch, { [key]: value })
  const field = launchFields.find(f => f.key === key)
  const label = key === 'resolution' ? t('Resolution') : t(field?.label ?? key)
  const valStr = typeof value === 'boolean' ? (value ? t('On') : t('Off')) : value == null ? t('Default') : t(formatChoiceLabel(String(value)))
  void saveConfig(`${label}: ${valStr}`).catch(() => undefined)
  refreshSettingsViewPreservingFocus()
}

function handleLaunchInput(target: HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement, key: keyof LaunchOptions): void {
  if (!target.reportValidity()) return
  const field = launchFields.find(f => f.key === key)
  let value: string | boolean | number | null = target.value
  if (target instanceof HTMLInputElement) {
    if (target.type === 'checkbox') value = target.checked
    else if (target.type === 'number') value = target.value === '' ? null : target.valueAsNumber
  } else if (key === 'subrenderWorkers') {
    value = Number(target.value)
  }
  if (
    typeof value === 'number' &&
    (!Number.isFinite(value) || (field?.control === 'integer' && !Number.isSafeInteger(value)))
  ) {
    setNotice(t('Enter a valid number for {0}.', field?.label ?? key), true)
    return
  }
  setLaunchOptionValue(key, value)
}

function applyHardwareTierPreset(tier: 'tier-8gb' | 'tier-12gb' | 'tier-16gb'): void {
  const nvidia = isNvidiaGpu()
  const upscaler = nvidia ? 'dlss' : 'fsr'
  const spec = {
    'tier-8gb': {
      console: 'series-s',
      upscaler_mode: 'balanced',
      texture_detail: '1 level down',
      keepMeshPipelines: 'off',
      label: t('6–8 GB'),
    },
    'tier-12gb': {
      console: 'series-s',
      upscaler_mode: 'quality',
      texture_detail: 'default',
      keepMeshPipelines: 'auto',
      label: t('12 GB'),
    },
    'tier-16gb': {
      console: 'series-x',
      upscaler_mode: 'ultra quality',
      texture_detail: 'default',
      keepMeshPipelines: 'on',
      label: t('16 GB+ Ultra'),
    },
  }[tier]

  config.launch.console = spec.console
  config.launch.keepMeshPipelines = spec.keepMeshPipelines
  config.launch.customUpscalerScale = null
  void saveConfig(`${t('Hardware Presets')}: ${spec.label}`).catch(() => undefined)
  for (const [k, v] of Object.entries({
    upscaler,
    upscaler_mode: spec.upscaler_mode,
    texture_detail: spec.texture_detail,
  })) {
    pendingSettingWrites[k] = v
    if (v === 'default') delete values[k]
    else values[k] = v
  }
  void flushSettingWrites(spec.label)
  updateHeroHeader()
  refreshSettingsViewPreservingFocus()
}

function applyGraphicsPreset(preset: 'performance' | 'balanced' | 'quality' | 'ultra'): void {
  const nvidia = isNvidiaGpu()
  const upscaler = nvidia ? 'dlss' : 'fsr'
  const specs = {
    performance: {
      console: 'series-s',
      upscaler_mode: 'performance',
      texture_detail: '1 level down',
      draw_scale: '75%',
      crowd_density: '75%',
      traffic_density: '75%',
      label: t('Performance'),
    },
    balanced: {
      console: 'series-s',
      upscaler_mode: 'balanced',
      texture_detail: 'default',
      draw_scale: 'default',
      crowd_density: 'default',
      traffic_density: 'default',
      label: t('Balanced'),
    },
    quality: {
      console: 'series-x',
      upscaler_mode: 'quality',
      texture_detail: 'default',
      draw_scale: 'default',
      crowd_density: 'default',
      traffic_density: 'default',
      label: t('Quality'),
    },
    ultra: {
      console: 'series-x',
      upscaler_mode: 'ultra quality',
      texture_detail: 'default',
      draw_scale: '125%',
      crowd_density: 'default',
      traffic_density: 'default',
      label: t('Ultra'),
    },
  }[preset]

  config.launch.console = specs.console
  config.launch.customUpscalerScale = null
  void saveConfig(`${t('Settings Presets')}: ${specs.label}`).catch(() => undefined)
  const updates: Record<string, string> = {
    upscaler,
    upscaler_mode: specs.upscaler_mode,
    texture_detail: specs.texture_detail,
    draw_scale: specs.draw_scale,
    crowd_density: specs.crowd_density,
    traffic_density: specs.traffic_density,
  }
  for (const [k, v] of Object.entries(updates)) {
    pendingSettingWrites[k] = v
    if (v === 'default') delete values[k]
    else values[k] = v
  }
  void flushSettingWrites(specs.label)
  refreshSettingsViewPreservingFocus()
}

function applyBestPreset(): void {
  const nvidia = isNvidiaGpu()
  if (nvidia) {
    config.launch.useMfgUnlocker = true
    void saveConfig(t('MFG-Unlocker: On')).catch(() => undefined)
    pendingSettingWrites.upscaler = 'dlss'
    pendingSettingWrites.upscaler_mode = 'quality'
    pendingSettingWrites.frame_generation = '2x'
    pendingSettingWrites.frame_generator = 'dlss'
    pendingSettingWrites.reflex = 'on'
    values.upscaler = 'dlss'
    values.upscaler_mode = 'quality'
    values.frame_generation = '2x'
    values.frame_generator = 'dlss'
    values.reflex = 'on'
    void flushSettingWrites(t('DLSS Quality + DLSS FG 2× + Reflex'))
  } else {
    pendingSettingWrites.upscaler = 'fsr'
    pendingSettingWrites.upscaler_mode = 'quality'
    pendingSettingWrites.frame_generation = '2x'
    pendingSettingWrites.frame_generator = 'fsr'
    values.upscaler = 'fsr'
    values.upscaler_mode = 'quality'
    values.frame_generation = '2x'
    values.frame_generator = 'fsr'
    void flushSettingWrites(t('FSR Quality + FSR FG 2×'))
  }
  refreshSettingsViewPreservingFocus()
}

async function resetActiveSettingsTab(): Promise<void> {
  if (settingsTab === 'keybinds') {
    capturingBind = null
    savingCount++
    updateSyncPill()
    try {
      const payload = await invoke<BindingsPayload>('reset_bindings', {
        bindingsPath: config.paths.bindings,
        gameDir: config.paths.gameDir,
      })
      bindingsState = payload.bindings
      bindingsPath = payload.path
      bindingsExists = payload.exists
      bindingsError = undefined
      if (!config.paths.bindings && payload.path) {
        config.paths.bindings = payload.path
        await invoke<void>('save_config', { config })
      }
      drawSettingsTabContent()
      flashSaved(t('Keybinds reset'))
    } catch (error) {
      setNotice(error, true)
    } finally {
      savingCount = Math.max(0, savingCount - 1)
      updateSyncPill()
    }
    return
  }

  const resetKeys = (keys: string[]) => {
    let launchChanged = false
    for (const key of keys) {
      if (key === 'resolution') {
        config.launch.resolution = boot.defaultLaunch.resolution
        launchChanged = true
        continue
      }
      const def = definitions.get(key)
      if (def && !def.launchOnly) {
        delete values[key]
        pendingSettingWrites[key] = 'default'
      } else if (key in boot.defaultLaunch) {
        Object.assign(config.launch, { [key]: boot.defaultLaunch[key as keyof LaunchOptions] })
        launchChanged = true
      }
    }
    return launchChanged
  }

  let launchChanged = false
  let tabLabel = ''
  if (settingsTab === 'graphics') {
    tabLabel = 'Graphics'
    launchChanged = resetKeys([...graphicsTabFields, ...postfxFields, ...worldFields])
  } else if (settingsTab === 'upscaling') {
    tabLabel = 'Upscaling & Frame Gen'
    launchChanged = resetKeys(upscalingTabFields)
  } else if (settingsTab === 'advanced') {
    tabLabel = 'Advanced'
    const allAdv = [
      ...advancedEngineFields,
      ...advancedOverrideFields,
      ...[...definitions.values()].filter(d => d.advanced).map(d => d.key),
    ]
    launchChanged = resetKeys(allAdv)
  }

  drawSettingsTabContent()
  if (launchChanged) await saveConfig(t('{0} reset', t(tabLabel)))
  await flushSettingWrites(t('{0} reset', t(tabLabel)))
}

/* ============================================================================
 * PC Setup
 * ============================================================================ */

let setupChecks: SetupCheck[] = []
let setupLoading = false
let setupBusy: string | null = null
let setupResults: Record<string, string> = {}
let saveSources: SaveSource[] | null = null
let savesExtra: string | null = null

/** Mirrors `pcsetup::recommended_preset` (Rust): console and texture detail by VRAM. */
function recommendedPreset(): { console: string; texture: string } | null {
  const gb = (hardware?.vramBytes ?? 0) / 2 ** 30
  if (gb <= 0) return null
  if (gb < 7) return { console: 'series-s', texture: '2 levels down' }
  if (gb < 11) return { console: 'series-s', texture: 'default' }
  return null
}

async function refreshSetup(): Promise<void> {
  if (setupLoading) return
  setupLoading = true
  if (tab === 'Setup') renderPane()
  try {
    const [checks, saves] = await Promise.all([
      invoke<SetupCheck[]>('pc_checks', {
        config,
        console: config.launch.console,
        texture: settingValue('texture_detail'),
      }),
      config.paths.dataDir
        ? invoke<SaveSource[]>('find_saves', { dataDir: config.paths.dataDir, extra: savesExtra })
        : Promise.resolve([] as SaveSource[]),
    ])
    setupChecks = checks
    saveSources = saves
  } catch (error) {
    setNotice(error, true)
  } finally {
    setupLoading = false
    if (tab === 'Setup') renderPane()
    updateSetupBadge()
  }
}

function updateSetupBadge(): void {
  const badge = el('nav-badge-setup')
  if (!badge) return
  const problems = setupChecks.filter(c => c.status === 'bad' || c.status === 'warn').length
  badge.hidden = problems === 0
  badge.textContent = String(problems)
}

async function applySetupFix(id: string): Promise<boolean> {
  setupBusy = id
  if (tab === 'Setup') renderPane()
  try {
    if (id === 'preset') {
      const preset = recommendedPreset()
      if (preset) {
        if (config.launch.console !== preset.console) {
          config.launch.console = preset.console
          await saveConfig(t('Console: Series S'))
        }
        if (preset.texture !== 'default' && settingValue('texture_detail') !== preset.texture) {
          saveTitleSetting('texture_detail', preset.texture, t('Texture Detail'))
          await flushSettingWrites(t('Recommended settings'))
        }
      }
      setupResults[id] = t('Recommended settings applied.')
    } else if (id === 'gpu') {
      await invoke<void>('open_link', { name: 'larpcity-releases' })
    } else if (id === 'driver') {
      await invoke<void>('open_link', { name: 'nvidia-driver' })
    } else {
      setupResults[id] = await invoke<string>('pc_fix', { config, id })
    }
    return true
  } catch (error) {
    setupResults[id] = String(error)
    return false
  } finally {
    setupBusy = null
  }
}

// Opening links and removing files require an explicit click on their own row.
function isBulkSetupFix(check: SetupCheck): boolean {
  return Boolean(check.fix) && !['gpu', 'driver', 'shaders'].includes(check.id)
}

async function applyAllSetupFixes(): Promise<void> {
  const fixable = setupChecks.filter(isBulkSetupFix)
  const errors: string[] = []
  for (const check of fixable) {
    if (!await applySetupFix(check.id)) errors.push(backendText(setupResults[check.id]))
  }
  await refreshSetup()
  if (errors.length) {
    setNotice(errors.join('\n'), true)
    return
  }
  const reboot = fixable.some(c => c.reboot)
  setNotice(reboot ? t('Recommended fixes applied. Restart Windows so the pagefile / GPU scheduling changes take effect.') : t('Recommended fixes applied.'))
}

function renderSetupRow(check: SetupCheck): string {
  const dot = check.status === 'ok' ? 'ok' : check.status === 'info' ? 'hollow' : 'warn'
  const label = check.status === 'ok' ? t('OK') : check.status === 'bad' ? t('Fix needed') : check.status === 'warn' ? t('Recommended') : t('Info')
  const busy = setupBusy === check.id
  const result = setupResults[check.id]
  const flags = [check.admin ? t('asks for admin') : '', check.reboot ? t('needs a restart') : ''].filter(Boolean).join(' · ')
  return `
    <article class="runtime-row setup-row" data-status="${esc(check.status)}">
      <div class="runtime-info">
        <div class="runtime-title-line">
          <span class="dot ${dot}"></span>
          <h2 class="runtime-title">${tx(check.title)}</h2>
          <span class="runtime-tag setup-tag-${esc(check.status)}">${esc(label)}</span>
        </div>
        <p class="runtime-detail">${esc(backendText(check.detail))}</p>
        ${result ? `<p class="runtime-files-note">${esc(backendText(result))}</p>` : ''}
      </div>
      <div class="runtime-actions">
        ${
          check.fix
            ? `<button type="button" class="btn sm ${check.status === 'bad' ? 'primary' : ''}" data-action="setup-fix" data-fix="${esc(check.id)}"${busy || setupBusy ? ' disabled' : ''} title="${esc(flags)}">
                ${busy ? icons.refresh : icons.check}<span>${esc(busy ? t('Applying…') : t(check.fix))}</span>
              </button>`
            : ''
        }
        ${flags && check.fix ? `<span class="setup-flags">${esc(flags)}</span>` : ''}
      </div>
    </article>`
}

function renderSaves(): string {
  if (!config.paths.dataDir) return ''
  const list = saveSources ?? []
  const rows = list.length
    ? list
        .map(src => {
          const when = src.newest ? new Date(src.newest * 1000).toLocaleString(getLanguage()) : t('unknown date')
          return `
            <article class="runtime-row">
              <div class="runtime-info">
                <div class="runtime-title-line">
                  <span class="dot ok"></span>
                  <h2 class="runtime-title">${tx(src.label)}</h2>
                  <span class="runtime-tag">${tx('Saves: {0}', src.slots)}</span>
                </div>
                <p class="runtime-detail">${tx('{0} · newest {1}', src.dataDir, when)}</p>
                ${setupResults['saves:' + src.dataDir] ? `<p class="runtime-files-note">${esc(setupResults['saves:' + src.dataDir])}</p>` : ''}
              </div>
              <div class="runtime-actions">
                <button type="button" class="btn sm primary" data-action="saves-import" data-source="${esc(src.dataDir)}"${setupBusy ? ' disabled' : ''}>
                  ${icons.download}<span>${tx('Import saves')}</span>
                </button>
              </div>
            </article>`
        })
        .join('')
    : `<div class="empty-state">${saveSources === null ? t('Looking for LarpCity saves…') : t('No LarpCity saves found automatically. Pick the LarpCity folder (the one with larp.exe or its data folder).')}</div>`
  return `
    <section class="runtimes-header-bar">
      <div class="runtimes-summary">
        <div class="runtimes-summary-top">
          <span class="card-title">${tx('Coming from LarpCity?')}</span>
        </div>
        <p class="runtime-detail">${tx('Bring your story saves over. Your current DAIRI saves are backed up first, never deleted.')}</p>
      </div>
      <div class="runtimes-top-actions">
        <button type="button" class="btn sm" data-action="saves-browse">${icons.folder}<span>${tx('Pick folder')}</span></button>
      </div>
    </section>
    <section class="card" aria-label="${tx('LarpCity saves')}">${rows}</section>`
}

function renderSetup(): string {
  const problems = setupChecks.filter(c => c.status === 'bad' || c.status === 'warn')
  const fixable = setupChecks.filter(isBulkSetupFix)
  const needsAdmin = fixable.some(c => c.admin)
  const list = setupChecks.length
    ? setupChecks.map(renderSetupRow).join('')
    : `<div class="empty-state">${setupLoading ? t('Checking your PC…') : t('Press Recheck to check your PC.')}</div>`
  return `
    <div class="runtimes-stack">
      <section class="runtimes-header-bar">
        <div class="runtimes-summary">
          <div class="runtimes-summary-top">
            <span class="card-title">${tx('PC Setup')}</span>
            <span class="readiness-pill">
              <span class="dot ${problems.length ? 'warn' : setupChecks.length ? 'ok' : 'hollow'}"></span>
              <span>${setupLoading ? t('Checking…') : problems.length ? t('{0} to look at', problems.length) : setupChecks.length ? t('Checks complete') : t('Not checked')}</span>
            </span>
          </div>
          <p class="runtime-detail">${needsAdmin ? tx('Some fixes ask for administrator approval once. ') : ''}${tx('Nothing changes until you press a button.')}</p>
        </div>
        <div class="runtimes-top-actions">
          <button type="button" class="btn sm" data-action="setup-recheck"${setupLoading ? ' disabled' : ''}>${icons.refresh}<span>${tx('Recheck')}</span></button>
          <button type="button" class="btn primary" data-action="setup-apply-all"${!fixable.length || setupBusy || setupLoading ? ' disabled' : ''}>
            ${icons.check}<span>${fixable.length ? t('Apply all recommended ({0})', fixable.length) : t('No automatic fixes')}</span>
          </button>
        </div>
      </section>
      <section class="card" aria-label="${tx('PC checks')}">${list}</section>
      ${renderSaves()}
    </div>`
}

function selectNav(next: NavId, focus = false): void {
  capturingBind = null
  if (next === 'Graphics') {
    settingsTab = 'graphics'
    if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      selectTab('Settings')
    }
  } else if (next === 'Controls') {
    settingsTab = 'keybinds'
    if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      selectTab('Settings')
    }
  } else if (next === 'Settings') {
    if (tab !== 'Settings' || settingsTab === 'graphics' || settingsTab === 'keybinds') {
      settingsTab = 'game'
    }
    if (tab === 'Settings') {
      drawSettingsTabContent()
      updateChrome()
    } else {
      selectTab('Settings')
    }
  } else {
    selectTab(next)
  }
  if (focus) el('tab-' + next)?.focus()
}

function selectTab(next: Tab, focus = false): void {
  if (tab !== next) {
    tab = next
    if (notice && !notice.error) setNotice()
    renderPane()
    const canvas = el('canvas')
    if (canvas) canvas.scrollTop = 0
    if (tab === 'Settings' || tab === 'Play') void refreshSettings()
    if (tab === 'Play' || tab === 'Console') void refreshBenchmarks()
    if (tab === 'Mods' || tab === 'Play') void refreshMods()
    if (tab === 'Runtimes' && !runtimeBusy) void refreshRuntimes()
    if (tab === 'Setup') void refreshSetup()
  }
  if (focus) el('tab-' + next)?.focus()
}

/* ============================================================================
 * Named Actions
 * ============================================================================ */

async function runAction(name: string, triggerBtn?: HTMLButtonElement): Promise<void> {
  switch (name) {
    case 'dismiss-notice':
      setNotice()
      break
    case 'notice-open-setup':
      selectTab('Setup')
      break
    case 'notice-open-graphics':
      settingsTab = 'graphics'
      selectTab('Settings')
      break
    case 'hero-play':
    case 'topbar-launch':
      if (process?.active) await stopProcess()
      else await launchProcess('play')
      break
    case 'stop-process':
      await stopProcess()
      break
    case 'rail-status':
      if (process?.active || process?.failed) selectTab('Console')
      else selectTab('Play')
      break
    case 'open-palette':
      setPaletteOpen(!paletteOpen)
      break
    case 'close-palette':
      setPaletteOpen(false)
      break
    case 'win-min':
      await getCurrentWindow().minimize()
      break
    case 'win-max':
      await getCurrentWindow().toggleMaximize()
      await syncWindowMaxState()
      break
    case 'win-close':
      await getCurrentWindow().close()
      break
    case 'palette-reset': {
      const activePreset = detectActivePreset(config.theme)
      const custom = hasCustomTokenOverrides(config.theme)
      config.theme = custom
        ? buildThemeForPreset(activePreset, config.theme)
        : buildThemeForPreset('crimson-carbon', config.theme)
      applyThemeToDocument(config.theme)
      drawPaletteDrawer()
      updatePaletteTrigger()
      await saveConfig()
      break
    }
    case 'palette-copy': {
      const css = formatCssTokensSnippet(config.theme)
      await navigator.clipboard.writeText(css)
      if (triggerBtn) {
        const prev = triggerBtn.innerHTML
        triggerBtn.innerHTML = `${icons.check}<span>${tx('Copied')}</span>`
        window.clearTimeout(copyFeedbackTimer)
        copyFeedbackTimer = window.setTimeout(() => {
          triggerBtn.innerHTML = prev
        }, 1600)
      }
      break
    }
    case 'clear-search': {
      search = ''
      const inp = el<HTMLInputElement>('setting-search')
      if (inp) {
        inp.value = ''
        inp.focus()
      }
      drawSettingsTabContent()
      break
    }
    case 'apply-best-preset':
      applyBestPreset()
      break
    case 'install-dlss-fg': {
      const stack = dlssFgStackState()
      const toInstall = stack.missingIds.length ? stack.missingIds : ['streamline', 'mfg']
      await installRuntimeIds(toInstall)
      if (isNvidiaGpu()) {
        applyBestPreset()
      }
      break
    }
    case 'reload-settings':
      await refreshSettings(true)
      break
    case 'reload-bindings':
      capturingBind = null
      await refreshBindings(true)
      break
    case 'reset-tab':
      await resetActiveSettingsTab()
      break
    case 'refresh-runtimes':
      await refreshRuntimes()
      break
    case 'copy-runtime-dir': {
      const dir = larpRootDir()
      if (!dir) break
      await navigator.clipboard.writeText(dir)
      setNotice(t('Copied runtime directory path.'))
      break
    }
    case 'toggle-autoscroll': {
      autoScroll = !autoScroll
      if (triggerBtn) triggerBtn.setAttribute('aria-pressed', String(autoScroll))
      if (autoScroll) {
        const output = el('log-console')
        if (output) output.scrollTop = output.scrollHeight
        const jump = el('jump-latest')
        if (jump) jump.hidden = true
      }
      break
    }
    case 'jump-latest': {
      autoScroll = true
      const toggleBtn = el('toggle-autoscroll')
      if (toggleBtn) toggleBtn.setAttribute('aria-pressed', 'true')
      const output = el('log-console')
      if (output) output.scrollTop = output.scrollHeight
      const jump = el('jump-latest')
      if (jump) jump.hidden = true
      break
    }
    case 'copy-logs': {
      const visible = filteredLogs()
      if (!visible.length) break
      await navigator.clipboard.writeText(visible.map(formatPlainLog).join(''))
      if (triggerBtn) {
        const prev = triggerBtn.innerHTML
        triggerBtn.innerHTML = `${icons.check}<span>${tx('Copied')}</span>`
        window.setTimeout(() => {
          triggerBtn.innerHTML = prev
        }, 1400)
      }
      break
    }
    case 'clear-logs':
      logLines = []
      updateConsoleFilterCounts()
      appendConsoleLines([], true)
      setNotice()
      break
    case 'open-logs':
      await invoke<void>('open_logs')
      break
    case 'refresh-mods':
      await refreshMods()
      break
    case 'open-mods-folder':
      await invoke<void>('open_mods_folder', { larpExe: config.paths.larpExe })
      await refreshMods()
      break
    case 'open-link':
      await invoke<void>('open_link', { name: triggerBtn?.dataset.link ?? '' })
      break
    case 'setup-recheck':
      setupResults = {}
      await refreshSetup()
      break
    case 'setup-pagefile':
      if (setupChecks.some(c => c.id === 'pagefile' && c.fix)) {
        const ok = await applySetupFix('pagefile')
        await refreshSetup()
        setNotice(setupResults.pagefile, !ok)
      }
      break
    case 'setup-fix': {
      const id = triggerBtn?.dataset.fix ?? ''
      if (id) {
        await applySetupFix(id)
        await refreshSetup()
      }
      break
    }
    case 'setup-apply-all':
      await applyAllSetupFixes()
      break
    case 'saves-browse': {
      const chosen = await open({ title: t('Select your LarpCity folder'), directory: true, multiple: false })
      if (typeof chosen === 'string') {
        savesExtra = chosen
        await refreshSetup()
        if (!(saveSources ?? []).length) setNotice(t('No saves found in that folder (looked for data\\7952987A\\saves).'), true)
      }
      break
    }
    case 'saves-import': {
      const source = triggerBtn?.dataset.source ?? ''
      if (source && config.paths.dataDir) {
        setupBusy = 'saves'
        renderPane()
        try {
          setupResults['saves:' + source] = await invoke<string>('import_saves', { source, dataDir: config.paths.dataDir })
        } catch (error) {
          setupResults['saves:' + source] = String(error)
        } finally {
          setupBusy = null
          renderPane()
        }
      }
      break
    }
    case 'check-update':
      await checkForUpdates(true)
      break
    case 'install-update':
      await installUpdate()
      break
    case 'dismiss-update':
      updateDismissed = true
      drawUpdateUi()
      break
    case 'copy-crash-report':
      if (crashReport) {
        await navigator.clipboard.writeText(crashReport.sanitizedReport)
        crashReportCopied = true
        renderCrashDoctor()
      }
      break
    case 'launch-safe-mode':
      await launchProcess('play', true)
      break
    case 'dismiss-crash-report':
      crashReport = null
      crashReportCopied = false
      renderCrashDoctor()
      break
    case 'pick-custom-backdrop':
      await pickCustomBackdropImage()
      break
    case 'refresh-benchmarks':
      await refreshBenchmarks(true)
      break
    case 'copy-benchmark-card':
      if (benchmarkHistory.benchmarkCardText) {
        await navigator.clipboard.writeText(benchmarkHistory.benchmarkCardText)
        setNotice(t('Copied benchmark card to clipboard.'))
      }
      break
    case 'copy-portwatch-report':
      if (benchmarkHistory.portwatchMarkdown) {
        await navigator.clipboard.writeText(benchmarkHistory.portwatchMarkdown)
        setNotice(t('Copied sanitized PortWatch report to clipboard.'))
      }
      break
    case 'export-profile':
      await exportDairiProfile()
      break
    case 'import-profile':
      await importDairiProfile()
      break
    case 'restore-last-good':
      await restoreLastGoodConfig()
      break
    case 'refresh-storage':
      await refreshStorage(true)
      break
    case 'clear-stale-temp':
      await clearStaleTempFiles()
      break
    case 'clear-dstorage-cache':
      await clearDstorageCache()
      break
    case 'check-streaming-health':
      await checkStreamingHealth()
      break
    case 'copy-diagnostic-bundle':
      await copyDiagnosticBundle()
      break
    case 'auto-tune-pc':
      await runAutoTuneForPc()
      break
    case 'dismiss-auto-tune':
      autoTuneResult = null
      renderPane()
      break
    case 'analyze-session':
      await runAnalyzeLastSession()
      break
    case 'tune-session':
      await runTuneFromLastSession()
      break
    case 'dismiss-session-tune':
      sessionTune = null
      renderPane()
      break
    case 'perf-preset-steady':
    case 'perf-preset-balanced':
    case 'perf-preset-max-fps':
      applyPerfPreset(name.slice('perf-preset-'.length) as PerfPreset)
      break
  }
}

/* ============================================================================
 * ZEROED911/dairi GitHub Release Updater (safe & graceful on 404/offline)
 * ============================================================================ */

function drawUpdateUi(): void {
  const version = boot?.appVersion || '2.5.1'
  const railBtn = el<HTMLButtonElement>('rail-update-btn')
  if (railBtn) {
    railBtn.disabled = updateChecking || updateInstalling
    const hasUpdate = Boolean(updateInfo?.updateAvailable)
    railBtn.classList.toggle('has-update', hasUpdate)
    if (updateChecking) {
      railBtn.innerHTML = `<span class="dot live"></span><span class="rail-update-ver">v${esc(version)}</span>`
      railBtn.title = t('Check for updates')
    } else if (hasUpdate && updateInfo) {
      railBtn.innerHTML = `<span class="dot live"></span><span class="rail-update-ver">${tx('Update v{0}', updateInfo.latestVersion)}</span>`
      railBtn.title = t('Update & Restart')
    } else {
      railBtn.innerHTML = `<span class="rail-update-ver">v${esc(version)}</span>`
      railBtn.title = t('Check for updates')
    }
  }

  const banner = el('update-banner')
  if (!banner) return
  if (!updateInfo?.updateAvailable || updateDismissed) {
    banner.hidden = true
    return
  }
  banner.hidden = false
  const progressLine = updateInstalling && updateProgress
    ? `<div class="update-banner-progress">${esc(backendText(updateProgress.message))}</div>`
    : ''
  banner.innerHTML = `
    <div class="update-banner-copy">
      <strong>${tx('Update v{0}', updateInfo.latestVersion)}</strong>
      <span>${esc(updateInfo.releaseName || `DAIRI v${updateInfo.latestVersion}`)}</span>
      ${progressLine}
    </div>
    <div class="update-banner-actions">
      <button type="button" class="btn sm primary" data-action="install-update"${updateInstalling ? ' disabled' : ''}>
        ${icons.download}<span>${tx('Update & Restart')}</span>
      </button>
      <button type="button" class="btn sm ghost" data-action="dismiss-update"${updateInstalling ? ' disabled' : ''}>
        ${icons.close}
      </button>
    </div>`
}

async function checkForUpdates(manual: boolean): Promise<void> {
  if (updateChecking || updateInstalling) return
  updateChecking = true
  drawUpdateUi()
  try {
    const info = await invoke<UpdateInfo>('check_update')
    updateInfo = info
    if (info.updateAvailable) {
      updateDismissed = false
    } else if (manual) {
      setNotice(info.notes || t('Up to date'))
    }
  } catch (error) {
    if (manual) setNotice(error, true)
  } finally {
    updateChecking = false
    drawUpdateUi()
  }
}

async function installUpdate(): Promise<void> {
  if (updateInstalling) return
  if (isBusyProcess()) {
    setNotice(t('Stop DAIRI before installing an update.'), true)
    return
  }
  updateInstalling = true
  updateProgress = { stage: 'prepare', message: 'Preparing update…', bytes: 0, total: null }
  updateChrome()
  try {
    await invoke<UpdateInfo>('install_update', { larpExe: config.paths.larpExe })
  } catch (error) {
    setNotice(error, true)
  } finally {
    updateInstalling = false
    updateProgress = undefined
    updateChrome()
  }
}

/* ============================================================================
 * Event Delegation & Keyboard Navigation
 * ============================================================================ */

function wireEvents(): void {
  app.addEventListener('click', async event => {
    const target = event.target as HTMLElement

    if (target.id === 'drawer-backdrop') {
      setPaletteOpen(false)
      return
    }

    const button = target.closest<HTMLButtonElement>('button')
    if (!button) return

    try {
      if (button.dataset.uiScale) {
        writeUiScale(button.dataset.uiScale)
        for (const b of document.querySelectorAll<HTMLButtonElement>('[data-ui-scale]')) {
          b.setAttribute('aria-pressed', String(b.dataset.uiScale === button.dataset.uiScale))
        }
        await applyUiScale()
        return
      } else if (button.dataset.kbCancel) {
        capturingBind = null
        drawSettingsTabContent()
        return
      } else if (button.dataset.kbBindEsc) {
        commitCapturedKey('Esc')
        return
      } else if (button.dataset.kbCapture) {
        const action = button.dataset.kbCapture
        const index = button.dataset.kbIndex !== undefined ? Number.parseInt(button.dataset.kbIndex, 10) : null
        capturingBind = { action, index: Number.isNaN(index as number) ? null : index }
        drawSettingsTabContent()
        return
      } else if (button.dataset.kbRemove && button.dataset.kbIndex !== undefined && bindingsState) {
        const action = button.dataset.kbRemove
        const idx = Number.parseInt(button.dataset.kbIndex, 10)
        const list = [...(bindingsState.keys[action] ?? [])]
        if (idx >= 0 && idx < list.length) {
          list.splice(idx, 1)
          bindingsState.keys[action] = list
          drawSettingsTabContent()
          void persistBindings(t('Keybind removed'))
        }
        return
      } else if (button.dataset.kbSprint && bindingsState) {
        bindingsState.sprintMode = button.dataset.kbSprint as SprintMode
        drawSettingsTabContent()
        void persistBindings(t('Sprint mode saved'))
        return
      } else if (button.dataset.kbPrompts && bindingsState) {
        bindingsState.prompts = button.dataset.kbPrompts as PromptStyle
        drawSettingsTabContent()
        void persistBindings(t('Button prompts saved'))
        return
      } else if (button.dataset.kbAutocenter && bindingsState) {
        bindingsState.vehicleAutoCenter = button.dataset.kbAutocenter as AutoCenterMode
        drawSettingsTabContent()
        void persistBindings(t('Vehicle auto-center saved'))
        return
      } else if (button.dataset.navTab) {
        selectNav(button.dataset.navTab as NavId)
      } else if (button.dataset.jumpSettings) {
        capturingBind = null
        settingsTab = button.dataset.jumpSettings as SettingsTab
        selectTab('Settings')
      } else if (button.dataset.tab) {
        capturingBind = null
        selectTab(button.dataset.tab as Tab)
      } else if (button.dataset.settingsTab) {
        capturingBind = null
        settingsTab = button.dataset.settingsTab as SettingsTab
        drawSettingsTabContent()
        updateChrome()
        const canvas = el('canvas')
        if (canvas) canvas.scrollTop = 0
      } else if (button.dataset.action) {
        await runAction(button.dataset.action, button)
      } else if (button.dataset.pick) {
        await pickPath(button.dataset.pick as keyof Paths | 'mfgUnlocker')
      } else if (button.dataset.clearPath) {
        await changePath(button.dataset.clearPath as keyof Paths | 'mfgUnlocker', '')
      } else if (button.dataset.process) {
        await launchProcess(button.dataset.process as ProcessKind)
      } else if (button.dataset.runtime) {
        await runRuntimeAction(button.dataset.runtime, button.dataset.package)
      } else if (button.dataset.backdropMode) {
        const mode = button.dataset.backdropMode as BackdropMode
        config.theme.backdropMode = mode
        config.theme.heroBackdrop = mode !== 'carbon'
        applyThemeToDocument(config.theme)
        if (mode === 'custom' && !config.theme.customBackdropPath) {
          await pickCustomBackdropImage()
          return
        }
        if (mode === 'custom' && config.theme.customBackdropPath && !customBackdropDataUri) {
          await loadCustomBackdropUri(config.theme.customBackdropPath)
        }
        syncHeroBackdrop()
        updateHeroHeader()
        drawSettingsTabContent()
        await saveConfig(t('Hero Backdrop'))
      } else if (button.dataset.openQuick) {
        await invoke<void>('open_quick_folder', { config, target: button.dataset.openQuick })
      } else if (button.dataset.toggleMod) {
        await toggleModFile(button.dataset.toggleMod)
      } else if (button.dataset.quarantineDll) {
        await quarantineRuntimeDll(button.dataset.quarantineDll)
      } else if (button.dataset.openRuntimeFolder !== undefined) {
        await openRuntimeFolderDialog(button.dataset.openRuntimeFolder)
      } else if (button.dataset.segKind && button.dataset.segKey && button.dataset.segValue !== undefined) {
        const kind = button.dataset.segKind
        const key = button.dataset.segKey
        const val = button.dataset.segValue
        if (kind === 'setting') {
          saveTitleSetting(key, val)
          refreshSettingsViewPreservingFocus()
        } else {
          setLaunchOptionValue(key as keyof LaunchOptions, val)
        }
      } else if (button.dataset.revertKind && button.dataset.revertKey) {
        const kind = button.dataset.revertKind
        const key = button.dataset.revertKey
        if (kind === 'setting') {
          saveTitleSetting(key, 'default')
          refreshSettingsViewPreservingFocus()
        } else if (key === 'mfgUnlocker') {
          await changePath('mfgUnlocker', '')
        } else {
          const defVal = boot.defaultLaunch[key as keyof LaunchOptions]
          setLaunchOptionValue(key as keyof LaunchOptions, defVal)
        }
      } else if (button.dataset.logFilter) {
        logFilter = button.dataset.logFilter as LogFilter
        for (const b of document.querySelectorAll<HTMLButtonElement>('[data-log-filter]')) {
          b.setAttribute('aria-pressed', String(b.dataset.logFilter === logFilter))
        }
        appendConsoleLines(logLines, true)
      } else if (button.dataset.hwPreset) {
        applyHardwareTierPreset(button.dataset.hwPreset as 'tier-8gb' | 'tier-12gb' | 'tier-16gb')
      } else if (button.dataset.graphicsPreset) {
        applyGraphicsPreset(button.dataset.graphicsPreset as 'performance' | 'balanced' | 'quality' | 'ultra')
      } else if (button.dataset.preset) {
        const nextPreset = button.dataset.preset as PresetId
        config.theme = buildThemeForPreset(nextPreset, config.theme)
        applyThemeToDocument(config.theme)
        syncHeroBackdrop()
        drawPaletteDrawer()
        updatePaletteTrigger()
        await saveConfig()
      }
    } catch (error) {
      setNotice(error, true)
    }
  })

  app.addEventListener('change', event => {
    const target = event.target as HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement
    if (target.dataset.launcherLanguage) {
      void changeLanguage(target.value).catch(error => setNotice(error, true))
    } else if (target.dataset.themeBackdrop) {
      config.theme.heroBackdrop = (target as HTMLInputElement).checked
      applyThemeToDocument(config.theme)
      syncHeroBackdrop()
      drawSettingsTabContent()
      void saveConfig()
    } else if (target.dataset.path) {
      void changePath(target.dataset.path as keyof Paths | 'mfgUnlocker', target.value.trim())
    } else if (target.dataset.setting) {
      saveTitleSetting(target.dataset.setting, target.value)
      refreshSettingsViewPreservingFocus()
    } else if (target.dataset.option === 'maximumPerformance' && target instanceof HTMLInputElement && target.checked) {
      void confirmMaximumPerformance(target)
    } else if (target.dataset.option) {
      handleLaunchInput(target, target.dataset.option as keyof LaunchOptions)
    } else if (target.dataset.kbBool && bindingsState) {
      const key = target.dataset.kbBool as
        | 'nativeAim'
        | 'invertY'
        | 'menuMouse'
        | 'keyboardDriving'
        | 'nativeActions'
        | 'wheelWeaponSwitch'
      bindingsState[key] = (target as HTMLInputElement).checked
      void persistBindings(t('Saved'))
    } else if (target.dataset.kbNum && bindingsState) {
      const key = target.dataset.kbNum as 'aimSensitivity' | 'sensitivity'
      const parsed = Number.parseFloat(target.value)
      if (Number.isFinite(parsed) && parsed > 0) {
        bindingsState[key] =
          key === 'aimSensitivity'
            ? Math.min(0.05, Math.max(0.00005, parsed))
            : Math.min(5, Math.max(0.005, parsed))
        drawSettingsTabContent()
        void persistBindings(t('Sensitivity saved'))
      } else {
        target.value = String(bindingsState[key])
      }
    } else if (target.dataset.swatchHex) {
      const token = target.dataset.swatchHex
      if (!isValidHex(target.value)) {
        const resolved = resolveEffectiveTokens(config.theme)
        target.value = resolved[token]
        target.removeAttribute('aria-invalid')
      }
    }
  })

  app.addEventListener('input', event => {
    const target = event.target as HTMLInputElement

    if (target.id === 'setting-search') {
      if (!search.trim()) untestedOpen = !!el<HTMLDetailsElement>('advanced-disclosure')?.open
      search = target.value
      const caret = target.selectionStart
      drawSettingsTabContent()
      const nextInp = el<HTMLInputElement>('setting-search')
      if (nextInp) {
        nextInp.focus()
        if (caret != null) nextInp.setSelectionRange(caret, caret)
      }
    } else if (target.dataset.themeOpacity) {
      const val = Math.min(85, Math.max(35, Number.parseInt(target.value, 10) || 75))
      config.theme.backdropOpacity = val
      const pct = ((val - 35) / (85 - 35)) * 100
      target.style.setProperty('--fill', `${pct.toFixed(1)}%`)
      const readout = el('backdrop-opacity-readout')
      if (readout) readout.textContent = `${val}%`
      applyThemeToDocument(config.theme)
      window.clearTimeout(backdropSaveTimer)
      backdropSaveTimer = window.setTimeout(() => {
        void saveConfig()
      }, 220)
    } else if (target.dataset.slider) {
      const key = target.dataset.slider
      const idx = Number.parseInt(target.value, 10)
      if (key === 'upscaler_sharpening') {
        const steps = ['off', '0.1', '0.2', '0.3', '0.4', '0.5', '0.6', '0.7', '0.8', '0.9', '1']
        saveTitleSetting(key, steps[idx] ?? 'default', undefined, 180)
        syncSliderInPlace(key)
      } else if (key === 'gamma') {
        saveTitleSetting(key, String(idx), undefined, 180)
        syncSliderInPlace(key)
      }
    } else if (target.dataset.kbRange && bindingsState) {
      const key = target.dataset.kbRange as 'aimSensitivity' | 'sensitivity'
      const parsed = Number.parseFloat(target.value)
      if (Number.isFinite(parsed) && parsed > 0) {
        bindingsState[key] = parsed
        const min = Number.parseFloat(target.min)
        const max = Number.parseFloat(target.max)
        const pct = Math.max(0, Math.min(100, ((parsed - min) / (max - min)) * 100))
        target.style.setProperty('--fill', `${pct}%`)
        const numInput = document.querySelector<HTMLInputElement>(`input[data-kb-num="${key}"]`)
        if (numInput) numInput.value = String(parsed)
        scheduleBindingsSave(t('Sensitivity saved'))
      }
    } else if (target.dataset.swatchPicker) {
      const key = target.dataset.swatchPicker
      const isCore = CORE_TOKEN_KEYS.includes(key as (typeof CORE_TOKEN_KEYS)[number])
      applyTokenColorChange(key, target.value, isCore)
    } else if (target.dataset.kbBool && bindingsState) {
      const key = target.dataset.kbBool as
        | 'nativeAim'
        | 'invertY'
        | 'menuMouse'
        | 'keyboardDriving'
        | 'nativeActions'
        | 'wheelWeaponSwitch'
      bindingsState[key] = (target as HTMLInputElement).checked
      void persistBindings(t('Saved'))
    } else if (target.dataset.kbNum && bindingsState) {
      const key = target.dataset.kbNum as 'aimSensitivity' | 'sensitivity'
      const parsed = Number.parseFloat(target.value)
      if (Number.isFinite(parsed) && parsed > 0) {
        bindingsState[key] =
          key === 'aimSensitivity'
            ? Math.min(0.05, Math.max(0.00005, parsed))
            : Math.min(5, Math.max(0.005, parsed))
        drawSettingsTabContent()
        void persistBindings(t('Sensitivity saved'))
      } else {
        target.value = String(bindingsState[key])
      }
    } else if (target.dataset.swatchHex) {
      const key = target.dataset.swatchHex
      if (isValidHex(target.value)) {
        const isCore = CORE_TOKEN_KEYS.includes(key as (typeof CORE_TOKEN_KEYS)[number])
        applyTokenColorChange(key, target.value, isCore)
      } else {
        target.setAttribute('aria-invalid', 'true')
      }
    }
  })

  app.addEventListener(
    'toggle',
    event => {
      const target = event.target as HTMLElement
      if (target.id === 'palette-tokens-disclosure') {
        tokensOpen = (target as HTMLDetailsElement).open
      } else if (target.id === 'advanced-disclosure') {
        untestedOpen = (target as HTMLDetailsElement).open
      } else if (target.id === 'kb-look-disclosure') {
        lookKeysOpen = (target as HTMLDetailsElement).open
      }
    },
    true,
  )

  document.addEventListener(
    'keydown',
    event => {
      if (capturingBind) {
        event.preventDefault()
        event.stopPropagation()
        if (event.key === 'Escape') {
          capturingBind = null
          drawSettingsTabContent()
          return
        }
        const token = domKeyToToken(event)
        if (token) commitCapturedKey(token)
        return
      }
      if (event.key === 'Escape' && paletteOpen) {
        event.preventDefault()
        setPaletteOpen(false)
        return
      }

    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k') {
      event.preventDefault()
      settingsTab = 'advanced'
      if (tab !== 'Settings') selectTab('Settings')
      else drawSettingsTabContent()
      el<HTMLInputElement>('setting-search')?.focus()
      return
    }

    if (!(event.target instanceof HTMLElement) || !event.target.closest('.topbar-tabs[role="tablist"]')) return
    const navIds = TOP_NAV.map(item => item.id)
    const index = Math.max(0, navIds.indexOf(activeNavId()))
    switch (event.key) {
      case 'ArrowUp':
      case 'ArrowLeft':
        selectNav(navIds[(index + navIds.length - 1) % navIds.length], true)
        break
      case 'ArrowDown':
      case 'ArrowRight':
        selectNav(navIds[(index + 1) % navIds.length], true)
        break
      case 'Home':
        selectNav(navIds[0], true)
        break
      case 'End':
        selectNav(navIds[navIds.length - 1], true)
        break
      default:
        return
    }
    event.preventDefault()
  }, true)

  document.addEventListener(
    'mousedown',
    event => {
      if (!capturingBind) return
      const target = event.target as HTMLElement | null
      if (target?.closest('[data-kb-cancel], [data-kb-bind-esc]')) return
      event.preventDefault()
      event.stopPropagation()
      const token = mouseButtonToToken(event.button)
      if (token) commitCapturedKey(token)
    },
    true,
  )

  document.addEventListener(
    'contextmenu',
    event => {
      if (capturingBind) {
        event.preventDefault()
      }
    },
    true,
  )

  document.addEventListener(
    'wheel',
    event => {
      if (!capturingBind || event.deltaY === 0) return
      event.preventDefault()
      event.stopPropagation()
      commitCapturedKey(event.deltaY < 0 ? 'WheelUp' : 'WheelDown')
    },
    { capture: true, passive: false },
  )

  window.addEventListener('focus', () => {
    void refreshSettings()
  })

  window.setInterval(() => {
    if (!document.hidden && (tab === 'Settings' || tab === 'Play')) {
      void refreshSettings()
    }
  }, 2500)

  window.setInterval(() => {
    if (!process?.active || !telemetry.startedAt) return
    updateTopbarLiveChip()
    updateHeroLiveReadout()
    updateShaderDrawer()
    const statusText = el('rail-status-text')
    if (statusText && process.kind === 'play') {
      statusText.textContent = t('Running · {0}', formatDuration(Date.now() - telemetry.startedAt))
    }
  }, 1000)
}

/* ============================================================================
 * Shell Bootstrap
 * ============================================================================ */

/* ============================================================================
 * UI Scale: the whole page zooms with the window (like a console launcher), so a
 * maximized window on a big screen gets bigger type and controls instead of empty
 * space. Design size 1040x700 = 100 %. A fixed scale can be picked in Appearance.
 * ============================================================================ */

const UI_SCALE_KEY = 'dairi.uiScale'
const LEGACY_UI_SCALE_KEY = 'vodka.uiScale'
const UI_SCALE_CHOICES: [string, string][] = [
  ['auto', 'Auto'],
  ['0.9', '90%'],
  ['1', '100%'],
  ['1.15', '115%'],
  ['1.3', '130%'],
]
let appliedZoom = 0

function readUiScale(): string {
  try {
    const value = localStorage.getItem(UI_SCALE_KEY) ?? localStorage.getItem(LEGACY_UI_SCALE_KEY)
    return value && UI_SCALE_CHOICES.some(([v]) => v === value) ? value : 'auto'
  } catch {
    return 'auto'
  }
}

function writeUiScale(value: string): void {
  try {
    localStorage.setItem(UI_SCALE_KEY, value)
  } catch {
    // storage unavailable: the choice lasts for this session only
  }
}

async function autoUiZoom(): Promise<number> {
  try {
    const win = getCurrentWindow()
    const [size, factor] = await Promise.all([win.innerSize(), win.scaleFactor()])
    const fit = Math.min(size.width / factor / 1040, size.height / factor / 700)
    return Math.min(1.5, Math.max(0.85, Math.round(fit * 20) / 20))
  } catch {
    return 1
  }
}

async function applyUiScale(): Promise<void> {
  const pref = readUiScale()
  const zoom = pref === 'auto' ? await autoUiZoom() : Number(pref)
  if (!Number.isFinite(zoom) || Math.abs(zoom - appliedZoom) < 0.001) return
  appliedZoom = zoom
  try {
    await getCurrentWebview().setZoom(zoom)
  } catch {
    // outside Tauri (vite dev in a browser): CSS zoom is close enough
    document.documentElement.style.zoom = String(zoom)
  }
}

function renderUiScaleControl(): string {
  const current = readUiScale()
  return `<div class="segmented" role="radiogroup" aria-label="${tx('Interface size')}">${UI_SCALE_CHOICES.map(
    ([value, label]) =>
      `<button type="button" class="seg-btn" data-ui-scale="${value}" aria-pressed="${value === current}">${tx(label)}</button>`,
  ).join('')}</div>`
}

async function syncWindowMaxState(): Promise<void> {
  try {
    const maximized = await getCurrentWindow().isMaximized()
    const frame = el('app-frame')
    if (frame) frame.classList.toggle('is-maximized', maximized)
    const btn = el<HTMLButtonElement>('win-max-btn')
    if (btn) {
      btn.innerHTML = maximized ? icons.winRestore : icons.winMax
      btn.setAttribute('aria-label', maximized ? t('Restore window') : t('Maximize window'))
      btn.title = maximized ? t('Restore') : t('Maximize')
    }
  } catch {
    // Ignore when running outside Tauri window context
  }
}

function mountShell(): void {
  const currentNav = activeNavId()
  app.innerHTML = `
    <div class="app-frame" id="app-frame">
      <div class="titlebar" data-tauri-drag-region>
        <span class="titlebar-caption" data-tauri-drag-region>DAIRI · ${tx('Standalone D3D12 Edition')}</span>
        <div class="win-controls" aria-label="${tx('Window controls')}">
          <button type="button" class="win-btn" data-action="win-min" title="${tx('Minimize')}" aria-label="${tx('Minimize window')}">${icons.winMin}</button>
          <button type="button" class="win-btn" id="win-max-btn" data-action="win-max" title="${tx('Maximize')}" aria-label="${tx('Maximize window')}">${icons.winMax}</button>
          <button type="button" class="win-btn close" data-action="win-close" title="${tx('Close')}" aria-label="${tx('Close window')}">${icons.winClose}</button>
        </div>
      </div>

      <div class="shell">
        <header class="topbar-nav" aria-label="${tx('Launcher navigation')}">
          <div class="brand-lockup" data-tauri-drag-region aria-label="DAIRI">
            <span class="brand-logo" data-tauri-drag-region>${icons.brand}</span>
            <span class="brand-wordmark" data-tauri-drag-region>DAIRI</span>
            <button type="button" class="rail-update-btn" id="rail-update-btn" data-action="check-update" title="${tx('Check for updates')}">
              <span class="rail-update-ver">v${esc(boot?.appVersion || '2.5.1')}</span>
            </button>
          </div>

          <nav class="topbar-tabs" role="tablist" aria-orientation="horizontal" aria-label="${tx('Primary views')}">
            ${TOP_NAV.map(
              item => `
              <button type="button" class="top-tab ${item.primary ? 'is-primary' : 'is-util'}" id="tab-${item.id}" role="tab"
                data-nav-tab="${item.id}" aria-controls="pane" aria-selected="${item.id === currentNav}" title="${tx(item.label)}">
                ${item.icon}
                <span class="top-tab-label">${tx(item.label)}</span>
                ${item.id === 'Runtimes' ? '<span class="nav-pill" id="nav-badge-runtimes" hidden>0</span>' : ''}
                ${item.id === 'Setup' ? '<span class="nav-pill" id="nav-badge-setup" hidden>0</span>' : ''}
                ${item.id === 'Console' ? '<span class="dot live" id="nav-dot-console" hidden></span>' : ''}
              </button>`,
            ).join('')}
          </nav>

          <div class="topbar-status">
            <button type="button" class="status-pill is-nighthawk" id="nav-nighthawk-pill" data-nav-tab="Mods" hidden>
              <span class="dot ok"></span>
              <span>${tx('NightHAWK READY')}</span>
            </button>
            <span class="status-pill is-gpu" id="nav-gpu-pill">${tx('Detecting…')}</span>
          </div>
        </header>

        <div class="workspace" id="workspace">
          <div class="hero-backdrop-layer" id="hero-backdrop-layer" aria-hidden="true" hidden>
            <img class="hero-backdrop-img" src="${heroBackdropUrl}" alt="">
            <div class="hero-backdrop-vignette"></div>
          </div>
          <main class="canvas" id="canvas">
            <div class="canvas-inner">
              <header class="page-head" id="page-head">
                <h1 class="page-title" id="topbar-title">${tx('Play')}</h1>
                <p class="page-meta" id="topbar-meta"></p>
              </header>
              <div class="update-banner" id="update-banner" role="region" aria-label="${tx('DAIRI update')}" hidden></div>
              <div class="crash-doctor-host" id="crash-doctor-host" role="region" aria-label="${tx('Crash Doctor')}" hidden></div>
              <div class="notice" id="notice" role="status" hidden></div>
              <div id="pane" role="tabpanel"></div>
            </div>
          </main>
        </div>
      </div>

      <footer class="actionbar">
        <button type="button" class="foot-status" data-action="rail-status" title="${tx('Show details')}">
          <span class="dot" id="rail-status-dot"></span>
          <span class="rail-status-text" id="rail-status-text" aria-live="polite">${tx('Initializing…')}</span>
          <span class="live-chip" id="topbar-live-chip" hidden>
            <span class="dot live"></span>
            <span class="live-chip-label" id="topbar-live-label"></span>
          </span>
        </button>
        <button type="button" class="btn text" data-process="shaders" title="${tx('Translate and cache the game\'s shaders ahead of play')}">
          ${icons.shaders}<span>${tx('Prepare Shaders')}</span>
        </button>
        <button type="button" class="btn primary btn-launch" id="topbar-launch" data-action="topbar-launch">
          ${icons.play}<span>${tx('Play')}</span>
        </button>
      </footer>
    </div>

    <div class="drawer-backdrop" id="drawer-backdrop"></div>
    <aside class="palette-drawer" id="palette-drawer" role="dialog" aria-label="${tx('Palette Studio')}" aria-hidden="true">
      <div class="drawer-head">
        <span class="drawer-head-title">${icons.palette}<span>${tx('Palette Studio')}</span></span>
        <button type="button" class="btn sm icon-only ghost" data-action="close-palette" aria-label="${tx('Close Palette Studio')}">${icons.close}</button>
      </div>
      <div class="drawer-body" id="palette-drawer-body"></div>
      <div class="drawer-foot">
        <button type="button" class="btn sm" id="palette-reset-btn" data-action="palette-reset">${tx('Reset')}</button>
        <button type="button" class="btn sm primary" data-action="palette-copy">${icons.copy}<span>${tx('Copy CSS Tokens')}</span></button>
      </div>
    </aside>`
}

async function changeLanguage(value: string): Promise<void> {
  const scroll = el('canvas')?.scrollTop ?? 0
  const preference = await setLanguage(value, boot.systemLanguage)
  if (!preference) return
  config.language = preference
  saveFlashText = ''
  if (notice && !notice.error) notice = undefined
  paletteOpen = false
  mountShell()
  renderPane()
  renderNotice()
  updateSetupBadge()
  void syncWindowMaxState()
  const canvas = el('canvas')
  if (canvas) canvas.scrollTop = scroll
  el('launcher-language')?.focus({ preventScroll: true })
  void saveConfig().catch(() => { /* saveConfig already reports errors. */ })
}

async function main(): Promise<void> {
  boot = await invoke<Bootstrap>('bootstrap')
  config = boot.config
  await setLanguage(config.language, boot.systemLanguage).catch(() => setLanguage('en', null))
  mountShell()
  definitions = new Map(boot.definitions.map(def => [def.key, def]))

  await Promise.all([
    listen<ProcessStatus>('process-status', ({ payload }) => {
      const wasActive = !!process?.active
      process = payload
      if (process.active && !wasActive) {
        resetLiveMetrics(process.kind)
        crashReport = null
        crashReportCopied = false
        renderCrashDoctor()
      }
      if (!process.active) {
        stopping = false
        telemetry.startedAt = null
        if (process.failed && process.crashReport) {
          crashReport = process.crashReport
          crashReportCopied = false
          renderCrashDoctor()
        }
        if (process.failed && process.message) {
          const refined = refineFailureNotice(process.message)
          setNotice(refined.text, true, refined.actions)
        } else {
          setNotice(process.message, process.failed)
        }
        if (process.kind === 'play') {
          void refreshSettings()
          void refreshBenchmarks()
          void refreshLastGood().then(() => renderPane())
        }
      }
      updateChrome()
    }),
    listen<LogLine[]>('process-log', ({ payload }) => {
      const ts = formatTimestamp()
      const currentKind = process?.kind
      const stamped: StoredLogLine[] = payload.map(line => {
        ingestLogMetrics(line)
        const looksShader =
          currentKind === 'shaders' ||
          /^(?:PROGRESS |programs\s+\d+|containers\s+\d+|DXIL\s+|replaced\s+\d+)/i.test(line.text.trim())
        return {
          ...line,
          category: looksShader ? 'shaders' : 'game',
          timestamp: ts,
        }
      })
      logLines.push(...stamped)
      if (logLines.length > MAX_LOG_LINES) {
        logLines.splice(0, logLines.length - MAX_LOG_LINES)
      }
      updateConsoleFilterCounts()
      if (tab === 'Console') appendConsoleLines(stamped)
    }),
    listen<RuntimeProgress>('runtime-progress', ({ payload }) => {
      runtimeProgress = payload
      updateTopbarLiveChip()
      if (tab === 'Runtimes') drawRuntimeProgress()
    }),
    listen<UpdateProgress>('update-progress', ({ payload }) => {
      updateProgress = payload
      drawUpdateUi()
    }),
  ])

  applyThemeToDocument(config.theme)
  wireEvents()
  renderPane()
  void syncWindowMaxState()
  void applyUiScale()
  window.addEventListener('resize', () => {
    void syncWindowMaxState()
    void applyUiScale()
  })

  if (boot.notice) {
    setNotice(boot.notice + '\n' + boot.configPath, true)
  }

  void refreshReady()
  void refreshSettings()
  void refreshBindings()
  if (config.paths.larpExe) {
    void refreshRuntimes(false)
  }
  drawUpdateUi()

  // Always open on Play first; refresh PC Setup diagnostics silently in the background.
  try {
    localStorage.setItem('dairi.setupSeen', '1')
  } catch {
    // No storage available.
  }
  void refreshSetup()

  void invoke<Hardware>('hardware_info')
    .then(result => {
      hardware = result
      if (tab === 'Play') {
        updateHeroHeader()
        updateFactsBar()
        updateQuickGraphics()
      } else if (tab === 'Settings' && settingsTab === 'upscaling') {
        drawSettingsTabContent()
      }
      updateChrome()
    })
    .catch(error => setNotice(error, true))

  void refreshMods()
  void refreshBenchmarks()
  void refreshStorage(false)
  void refreshLastGood().then(() => renderPane())
  if (config.theme.backdropMode === 'custom' && config.theme.customBackdropPath) {
    void loadCustomBackdropUri(config.theme.customBackdropPath)
  }

  // Silent background check against ZEROED911/dairi releases (404/offline safe).
  void checkForUpdates(false)
}

async function loadCustomBackdropUri(path: string): Promise<void> {
  if (!path) {
    customBackdropDataUri = null
    return
  }
  try {
    customBackdropDataUri = await invoke<string>('read_custom_backdrop', { path })
    syncHeroBackdrop()
    if (tab === 'Play') updateHeroHeader()
  } catch {
    customBackdropDataUri = null
  }
}

async function pickCustomBackdropImage(): Promise<void> {
  const chosen = await open({
    title: t('Choose Custom Backdrop Image'),
    directory: false,
    multiple: false,
    defaultPath: config.theme.customBackdropPath || undefined,
    filters: [{ name: t('Image files'), extensions: ['jpg', 'jpeg', 'png', 'webp'] }],
  })
  if (typeof chosen !== 'string') {
    drawSettingsTabContent()
    return
  }
  try {
    const uri = await invoke<string>('read_custom_backdrop', { path: chosen })
    customBackdropDataUri = uri
    config.theme.backdropMode = 'custom'
    config.theme.heroBackdrop = true
    config.theme.customBackdropPath = chosen
    applyThemeToDocument(config.theme)
    syncHeroBackdrop()
    updateHeroHeader()
    drawSettingsTabContent()
    await saveConfig(t('Custom Backdrop Image'))
  } catch (error) {
    setNotice(error, true)
  }
}

async function refreshBenchmarks(notify = false): Promise<void> {
  try {
    benchmarkHistory = await invoke<BenchmarkHistory>('list_benchmarks', { config })
    if (tab === 'Play' || tab === 'Console') renderPane()
    if (notify) {
      setNotice(
        benchmarkHistory.runs.length
          ? t('Loaded {0} benchmark runs.', benchmarkHistory.runs.length)
          : t('No F11 benchmarks recorded yet.'),
      )
    }
  } catch {
    // Non-fatal if logs folder does not exist yet.
  }
}

async function exportDairiProfile(): Promise<void> {
  const dest = await save({
    title: t('Export DAIRI Profile'),
    defaultPath: 'dairi-profile.dairi-profile.json',
    filters: [{ name: t('DAIRI Profile'), extensions: ['json'] }],
  })
  if (typeof dest !== 'string') return
  try {
    await flushSettingWrites()
    await Promise.all([configQueue, settingsQueue])
    await invoke<void>('export_profile', { config, path: dest })
    setNotice(t('Exported DAIRI profile to {0}.', baseName(dest)))
  } catch (error) {
    setNotice(error, true)
  }
}

async function importDairiProfile(): Promise<void> {
  const src = await open({
    title: t('Import DAIRI Profile'),
    directory: false,
    multiple: false,
    filters: [{ name: t('DAIRI Profile'), extensions: ['json'] }],
  })
  if (typeof src !== 'string') return
  try {
    const nextConfig = await invoke<Config>('import_profile', { config, path: src })
    config = nextConfig
    await setLanguage(config.language, boot.systemLanguage).catch(() => setLanguage('en', null))
    applyThemeToDocument(config.theme)
    customBackdropDataUri = null
    if (config.theme.backdropMode === 'custom' && config.theme.customBackdropPath) {
      await loadCustomBackdropUri(config.theme.customBackdropPath)
    }
    mountShell()
    values = {}
    bindingsState = undefined
    await Promise.all([refreshSettings(), refreshBindings()])
    renderPane()
    setNotice(t('Imported DAIRI profile from {0} (previous files backed up).', baseName(src)))
  } catch (error) {
    setNotice(error, true)
  }
}

async function refreshLastGood(): Promise<void> {
  try {
    lastGood = await invoke<LastGoodInfo>('last_good_config')
  } catch {
    lastGood = { available: false, savedAt: 0 }
  }
}

async function restoreLastGoodConfig(): Promise<void> {
  if (!lastGood.available) return
  try {
    await flushSettingWrites()
    await Promise.all([configQueue, settingsQueue])
    const nextConfig = await invoke<Config>('restore_last_good_config', { config })
    config = nextConfig
    await setLanguage(config.language, boot.systemLanguage).catch(() => setLanguage('en', null))
    applyThemeToDocument(config.theme)
    mountShell()
    values = {}
    bindingsState = undefined
    await Promise.all([refreshSettings(), refreshBindings()])
    renderPane()
    setNotice(t('Restored the last good configuration (previous files backed up).'))
  } catch (error) {
    setNotice(error, true)
  }
}

async function refreshStorage(rerender = true): Promise<void> {
  if (storageBusy) return
  storageBusy = true
  try {
    storageInfo = await invoke<StorageInfo>('storage_info', { config })
  } catch {
    // Non-fatal if cache directories are not yet created.
  } finally {
    storageBusy = false
    if (rerender && tab === 'Settings' && settingsTab === 'game') {
      drawSettingsTabContent()
    }
  }
}

async function checkStreamingHealth(): Promise<void> {
  if (healthBusy) return
  healthBusy = true
  try {
    streamingHealth = await invoke<StreamingHealth>('streaming_health', { config })
  } catch (error) {
    setNotice(error, true)
  } finally {
    healthBusy = false
    if (tab === 'Settings' && settingsTab === 'game') drawSettingsTabContent()
  }
}

async function copyDiagnosticBundle(): Promise<void> {
  if (healthBusy) return
  healthBusy = true
  try {
    const bundle = await invoke<string>('diagnostic_bundle', { config })
    await navigator.clipboard.writeText(bundle)
    setNotice(t('Copied sanitized diagnostic bundle to clipboard.'))
  } catch (error) {
    setNotice(error, true)
  } finally {
    healthBusy = false
    if (tab === 'Settings' && settingsTab === 'game') drawSettingsTabContent()
  }
}

async function clearStaleTempFiles(): Promise<void> {
  if (storageBusy || isBusyProcess()) return
  storageBusy = true
  try {
    const prevBytes = storageInfo?.staleTempBytes ?? 0
    storageInfo = await invoke<StorageInfo>('clear_stale_temp', { config })
    const freed = Math.max(0, prevBytes - storageInfo.staleTempBytes)
    setNotice(t('Cleared stale temporary files ({0} freed).', formatBytes(freed)))
  } catch (error) {
    setNotice(error, true)
  } finally {
    storageBusy = false
    if (tab === 'Settings' && settingsTab === 'game') {
      drawSettingsTabContent()
    }
  }
}

/** Asks once, in plain words, before "Maximum performance" changes Windows settings. */
async function confirmMaximumPerformance(target: HTMLInputElement): Promise<void> {
  const yes = await ask(t("Maximum performance changes these Windows settings while the game runs: the fastest power plan, and the processor at full speed with no parked cores; the game runs above normal priority. All of it is put back when the game closes. On an NVIDIA card, the game's own driver profile also prefers maximum performance; it acts only while the game runs and is put back at the first start after you turn this off. Windows may ask for administrator approval. The PC uses more power and may run warmer. Turn it on?"), { title: t('Maximum performance'), kind: 'info' }).catch(() => false)
  if (!yes) {
    target.checked = false
    return
  }
  handleLaunchInput(target, 'maximumPerformance')
}

async function clearDstorageCache(): Promise<void> {
  if (storageBusy || isBusyProcess()) return
  storageBusy = true
  try {
    const prevBytes = storageInfo?.dstorageCacheBytes ?? 0
    storageInfo = await invoke<StorageInfo>('clear_dstorage_cache', { config })
    const freed = Math.max(0, prevBytes - storageInfo.dstorageCacheBytes)
    setNotice(t('Cleared the DirectStorage cache ({0} freed).', formatBytes(freed)))
  } catch (error) {
    setNotice(error, true)
  } finally {
    storageBusy = false
    if (tab === 'Settings' && settingsTab === 'game') {
      drawSettingsTabContent()
    }
  }
}

async function refreshMods(): Promise<void> {
  try {
    modsStatus = await invoke<ModsStatus>('mods_status', { larpExe: config.paths.larpExe })
    if (tab === 'Play') {
      renderPane()
      return
    } else if (tab === 'Mods') {
      renderPane()
      return
    }
    updateChrome()
  } catch {
    // Non-fatal if mods folder cannot be read yet.
  }
}

async function quarantineRuntimeDll(fileName: string): Promise<void> {
  try {
    modsStatus = await invoke<ModsStatus>('quarantine_runtime_dll', {
      larpExe: config.paths.larpExe,
      fileName,
    })
    setNotice(t('Quarantined {0} safely.', fileName))
    renderPane()
  } catch (error) {
    setNotice(error, true)
  }
}

async function runAutoTuneForPc(): Promise<void> {
  try {
    const result = await invoke<AutoTuneResult>('auto_tune_hardware', { config })
    config.launch = result.launch
    autoTuneResult = result
    const settingChanges = Object.entries(result.settings ?? {})
    for (const [key, value] of settingChanges) {
      pendingSettingWrites[key] = value
      values[key] = value
    }
    if (settingChanges.length) void flushSettingWrites(t('Auto-Tune for My PC'))
    await saveConfig(t('Auto-Tune applied cleanly for your PC.'))
    renderPane()
  } catch (error) {
    setNotice(error, true)
  }
}

async function runTuneFromLastSession(): Promise<void> {
  sessionBusy = true
  renderPane()
  try {
    const result = await invoke<SessionTune>('tune_from_last_session', { config })
    sessionTune = result
    const changes = Object.entries(result.settings ?? {})
    for (const [key, value] of changes) {
      pendingSettingWrites[key] = value
      values[key] = value
    }
    if (changes.length) void flushSettingWrites(t('Tune from Last Session'))
  } catch (error) {
    setNotice(error, true)
  } finally {
    sessionBusy = false
    renderPane()
  }
}

async function runAnalyzeLastSession(): Promise<void> {
  sessionBusy = true
  renderPane()
  try {
    sessionAnalysis = await invoke<SessionAnalysis>('analyze_last_session', { config })
    if (!sessionAnalysis.found) {
      setNotice(t('No launcher.log found to analyze yet.'))
    }
  } catch (error) {
    setNotice(error, true)
  } finally {
    sessionBusy = false
    renderPane()
  }
}

async function toggleModFile(fileName: string): Promise<void> {
  try {
    modsStatus = await invoke<ModsStatus>('toggle_mod', {
      larpExe: config.paths.larpExe,
      fileName,
    })
    if (tab === 'Mods') renderPane()
    else updateChrome()
  } catch (error) {
    setNotice(error, true)
  }
}

void main().catch(error => {
  if (!el('notice')) mountShell()
  setNotice(error, true)
})
