export type Values = Record<string, string>
export type Language =
  | 'auto'
  | 'ar'
  | 'en'
  | 'zh-CN'
  | 'zh-TW'
  | 'es'
  | 'pt-BR'
  | 'fr'
  | 'de'
  | 'ru'
  | 'it'
  | 'pl'
  | 'tr'
  | 'ko'
export type Tab = 'Play' | 'Setup' | 'Settings' | 'Mods' | 'Runtimes' | 'Console'
export type ProcessKind = 'play' | 'shaders' | 'profile'
export type SettingsTab = 'graphics' | 'upscaling' | 'keybinds' | 'game' | 'advanced'
export type SprintMode = 'click' | 'hold' | 'tap' | 'holda'
export type PromptStyle = 'auto' | 'keys' | 'xbox' | 'playstation'
export type AutoCenterMode = 'auto' | 'off' | 'on'
export type LogFilter = 'all' | 'game' | 'shaders'
export type PresetId = 'crimson-carbon' | 'ember' | 'obsidian' | 'paper' | 'zinc' | 'chalk' | 'ink'
export type BackendPresetId = 'crimson-carbon' | 'ember' | 'obsidian' | 'paper' | 'zinc' | 'chalk'

export interface Paths {
  gameDir: string
  larpExe: string
  dataDir: string
  cacheDir: string
  bindings: string
  shaderReplace: string
}

export interface LaunchOptions {
  console: string
  resolution: string
  skipIntro: boolean
  streamBudget: number | null
  cardBudget: number | null
  keptMipsMb: number | null
  ultimateEdition: boolean
  viceCityPack: boolean
  dlssPreset: string
  dlssInt8: string
  rt: string
  mipBias: number | null
  subrenderWorkers: number
  lazyPipelines: boolean
  perfOverlay: boolean
  hidePipelineBanner: boolean
  autoMinimize: boolean
  gameLanguage: string
  ultrawide: boolean
  allowTearing: boolean
  vsync: boolean
  asyncCompute: boolean
  weatherFix: boolean
  dsTriggers: boolean
  dsTriggerStrength: string
  dsLightbar: string
  dsHaptics: boolean
  dstorageCacheGb: number | null
  useMfgUnlocker: boolean
  mfgUnlocker: string
  keepMeshPipelines: string
  submitAhead: 'auto' | 'on' | 'off'
  firstPersonFov: number | null
  customUpscalerScale: number | null
  customEnv: string
  perfOverQuality: boolean
  maximumPerformance: boolean
}

export type BackdropMode = 'classic' | 'carbon' | 'custom'

export interface Theme {
  preset: string
  colors: Values
  heroBackdrop: boolean
  backdropMode: BackdropMode
  customBackdropPath: string
  backdropOpacity: number
}

export interface Config {
  paths: Paths
  launch: LaunchOptions
  theme: Theme
  language: Language
}

export interface Definition {
  key: string
  label: string
  description: string
  choices: string[]
  defaultDetail: string | null
  advanced: boolean
  launchOnly: boolean
}

export interface Bootstrap {
  appVersion: string
  systemLanguage: string | null
  config: Config
  configPath: string
  defaultLaunch: LaunchOptions
  definitions: Definition[]
  notice: string | null
}

export interface UpdateInfo {
  currentVersion: string
  latestVersion: string
  updateAvailable: boolean
  releaseName: string
  releaseUrl: string
  notes: string
  assetUrl: string | null
  assetSize: number | null
  checksumsUrl: string | null
  source?: string
}

export interface UpdateProgress {
  stage: string
  message: string
  bytes: number
  total: number | null
}

export interface Hardware {
  gpu: string | null
  vendorId?: number | null
  deviceId?: number | null
  gpuArch?: string
  vramBytes: number | null
  totalRamBytes: number | null
  logicalCores: number
  physicalCores?: number
  os: string
  nativeMfg: boolean
}

export interface AutoTuneResult {
  launch: LaunchOptions
  /** settings.ini changes: AMD / Intel only (empty on NVIDIA). */
  settings: Record<string, string>
  reasons: string[]
  summary: string
}

export interface TuneReason {
  code: 'none' | 'uneven' | 'latency' | 'fg_auto' | 'boost' | 'crowd' | 'upscaler' | 'even'
  args: string[]
}

/** "Tune from Last Session": settings.ini changes and why. */
export interface SessionTune {
  found: boolean
  settings: Record<string, string>
  reasons: TuneReason[]
  reason: string
}

export interface SessionAnalysis {
  found: boolean
  sampleCount: number
  durationSecs: number
  medianFps: number
  meanFps: number
  p95Fps: number
  avgPrepMs: number
  maxPrepMs: number
  maxThinWaitMs: number
  peakVramMb: number
  warnCount: number
  errorCount: number
  watchdogAlerts: number
  hints: string[]
}

export interface ModEntry {
  name: string
  fileName: string
  enabled: boolean
  sizeBytes: number
  isNighthawk: boolean
}

export interface ModConflict {
  code: string
  severity: string
  title: string
  detail: string
  culpritFile?: string
}

export interface ModsStatus {
  count: number
  disabledCount: number
  hasNighthawk: boolean
  dir: string
  entries: ModEntry[]
  conflicts: ModConflict[]
}

export interface BenchmarkRun {
  fileName: string
  timestamp: string
  durationSecs: number
  frames: number
  avgFps: number
  low1Fps: number
  low01Fps: number
  avgPrepMs: number
  maxThinWaitMs: number
  vramPeakMb: number
  gpu: string
  cpu: string
  version: string
}

export interface BenchmarkDelta {
  fpsDeltaPct: number
  low1DeltaPct: number
  prepDeltaMs: number
  thinWaitDeltaMs: number
}

export interface BenchmarkHistory {
  runs: BenchmarkRun[]
  delta: BenchmarkDelta | null
  benchmarkCardText: string
  portwatchMarkdown: string
}

export interface LastGoodInfo {
  available: boolean
  savedAt: number
}

export type Tri = 'on' | 'off' | 'unknown'

/** `power::StreamingHealth`: the Storage & Streaming Health summary. */
export interface StreamingHealth {
  hags: Tri
  rebar: Tri
  pagefile: 'ok' | 'warn' | 'bad' | 'info'
  store: {
    state: 'missing' | 'healthy' | 'rebuild' | 'torn' | 'damaged'
    entries: number
    damaged: number
    bytes: number
  }
  shaderReplacements: number
  foreignShaderFiles: number
}

export interface StorageInfo {
  shaderCacheBytes: number
  compiledPipelineCount: number
  dstorageCacheBytes: number
  staleTempBytes: number
  staleTempFiles: number
}

export interface CrashReport {
  category: string
  title: string
  summary: string
  suggestion: string
  exitCode: string
  sanitizedReport: string
  culpritModule?: string | null
}

export interface ProcessStatus {
  kind: ProcessKind
  active: boolean
  message: string
  done: number | null
  total: number | null
  etaS?: number | null
  failed: boolean
  crashReport?: CrashReport | null
}

export interface LogLine {
  source: string
  text: string
}

export interface StoredLogLine extends LogLine {
  category: 'game' | 'shaders'
  timestamp: string
}

export interface Package {
  id: string
  title: string
  detail: string
  folder: string
  status: 'Verified' | 'Installed' | 'Missing'
  missing: string[]
  mismatched: string[]
}

export interface RuntimeProgress {
  id: string
  message: string
  bytes: number
  total: number | null
}

export interface PathCheckState {
  state: 'ok' | 'missing' | 'optional' | 'error'
  detail: string
}

export interface ShaderStats {
  translated: number | null
  total: number | null
  cached: number | null
  pipelines: number | null
}

export interface LiveTelemetry {
  startedAt: number | null
  fps: number | null
  frameMs: number | null
}

export interface Bindings {
  /** bindings.ini `Enabled`; false when the user turned DAIRI's mouse & keyboard off (e.g. for TrueKeys). Not editable in the UI, only round-tripped. */
  enabled: boolean
  sensitivity: number
  nativeAim: boolean
  aimSensitivity: number
  invertY: boolean
  menuMouse: boolean
  prompts: PromptStyle
  keyboardDriving: boolean
  vehicleAutoCenter: AutoCenterMode
  nativeActions: boolean
  wheelWeaponSwitch: boolean
  sprintMode: SprintMode
  keys: Record<string, string[]>
}

export interface BindingsPayload {
  path: string
  exists: boolean
  bindings: Bindings
}

export interface SetupCheck {
  id: string
  title: string
  status: 'ok' | 'warn' | 'bad' | 'info'
  detail: string
  fix?: string | null
  admin: boolean
  reboot: boolean
}

export interface SaveSource {
  dataDir: string
  label: string
  slots: number
  newest: number
}
