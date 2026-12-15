import { advancedEngineFields, graphicsTabFields, postfxFields, upscalingTabFields, worldFields } from './controls'
import { t } from './i18n'
import { flushSettingWrites, saveConfig } from './persistence'
import { formatChoiceLabel, isNvidiaGpu, settingValue } from './render'
import { state } from './state'
import { type LaunchOptions, type Values } from './types'
import { views } from './views'

type GraphicsPreset = {
  launch: Partial<LaunchOptions>
  settings: Values
}

// VIper: game options behind the FPS presets, all from the game's own settings
// block. `lighter` trims costly effects that are hard to see in motion and
// `lowest` follows LarpCity's 8 GB profile (larp #1208). Their values are the
// game's lowest steps, so on any console profile they can only reduce work.
const lighter: Values = {
  rt_local_shadows: 'low', rt_lod_light_shadows: 'off', volumetrics_quality: 'low',
  volumetrics_lighting_quality: 'low', volumetrics_raymarch_resolution_unclamped: 'off',
  ssro_sample_count: '1', water_simulation_quality: 'low', shadow_particle_shadows: 'off',
  lens_flares_screen_res_div_exponent: '4', vrs_enabled: 'on',
}
const lowest: Values = {
  ...lighter,
  bvh_quality: 'low', rt_directional_shadows: 'low', rt_dynamic_shadows: 'off', directional_shadow_quality: 'low',
  global_illumination_quality: 'low', lighting_quality: 'low', local_shadow_quality: 'low', mirror_quality: 'low',
  particle_quality: 'low', reflection_quality: 'low', subsurface_scatter_quality: 'low', tessellation: 'low',
  water_quality: 'low', water_lighting_quality: 'low', water_surface_wave_sim_quality: 'low',
  water_tessellation_quality: 'low', water_reflection_res_x: '256', water_reflection_res_y: '128',
  directional_screen_space_shadow_quality: '0', shadow_alpha_shadow_quality: 'low', shadow_grass_shadows: 'low',
  shadow_long_shadows: 'off', shadow_soft_shadows: 'low', tree_tessellation_enabled: 'off', pom_quality: 'low',
  hair_simulation_quality: 'low',
}

const profiles: {
  id: string, label: string, console: string, mode: string, texture: string, draw: string, density: string, blur: string
  native?: boolean, steady?: boolean, extra?: Values
}[] = [
  // VIper: the game's own picture. No replacement upscaler, no generated frames.
  { id: 'original', label: 'Original look', console: 'series-s', mode: 'off', texture: 'full', draw: '100%', density: '100%', blur: 'default' },
  { id: 'steady-30', label: 'Steady 30', console: 'series-s', mode: 'quality', texture: 'full', draw: '100%', density: '80%', blur: 'default', native: true, steady: true, extra: lighter },
  { id: 'smooth', label: 'Smooth', console: 'series-s', mode: 'quality', texture: 'full', draw: '100%', density: '80%', blur: 'default', native: true, extra: lighter },
  { id: 'max-fps', label: 'Max FPS', console: 'series-s', mode: 'performance', texture: '1 level down', draw: '60%', density: '50%', blur: 'off', native: true, extra: lowest },
  { id: 'performance', label: 'Performance', console: 'series-s', mode: 'performance', texture: '1 level down', draw: '80%', density: '65%', blur: 'off' },
  { id: 'balanced', label: 'Balanced', console: 'series-s', mode: 'quality', texture: 'full', draw: '100%', density: '100%', blur: 'default' },
  { id: 'quality', label: 'Quality', console: 'series-x', mode: 'native', texture: 'full', draw: '125%', density: '100%', blur: 'default' },
]

function presetOverrides(): [string, string][] {
  const pins = state.config.linux?.pins
  if (!pins) return []
  return (['upscaler', 'upscaler_mode', 'frame_generation'] as const)
    .flatMap(key => pins[key] ? [[key, pins[key]]] : [])
}

function upscalingPreset(nvidia: boolean, mode: string): GraphicsPreset {
  const provider = nvidia ? 'dlss' : 'fsr'
  const settings: Values = {
    upscaler: provider, upscaler_mode: mode, frame_generator: provider, frame_generation: '2x',
  }
  // Compute the writable subset once. Matching, preview and apply must agree.
  for (const [key] of presetOverrides()) delete settings[key]
  if (nvidia) settings.reflex = 'on'
  return { launch: nvidia ? { useMfgUnlocker: true } : {}, settings }
}

function originalPreset(): GraphicsPreset {
  const settings: Values = { upscaler: 'off', frame_generation: 'off' }
  for (const [key] of presetOverrides()) delete settings[key]
  return { launch: {}, settings }
}

function graphicsPresets() {
  const nvidia = isNvidiaGpu()
  return profiles.map(profile => {
    const original = profile.mode === 'off'
    const { launch, settings } = original ? originalPreset() : upscalingPreset(nvidia, profile.mode)
    if (profile.native) {
      // Real frames only: frame generation costs GPU time and memory.
      settings.frame_generation = 'off'
      delete settings.frame_generator
      delete launch.useMfgUnlocker
    }
    Object.assign(settings, profile.extra)
    if (profile.steady) {
      // Reflex stays on. Frame Warp turns each picture to the newest camera
      // input just before it is shown.
      Object.assign(launch, { holdFrameRate: true })
      Object.assign(settings, { frame_rate: '30', ...(nvidia ? { frame_warp: 'on' } : {}) })
      for (const [key] of presetOverrides()) delete settings[key]
    }
    launch.console = profile.console
    Object.assign(settings, {
      texture_detail: profile.texture, draw_scale: profile.draw, crowd_density: profile.density,
      traffic_density: profile.density, motion_blur: profile.blur, depth_of_field: profile.blur,
    })
    const mode = profile.mode === 'native' && !nvidia ? t('Native') : formatChoiceLabel(profile.mode)
    const description = [
      profile.console === 'series-s' ? 'Series S' : 'Series X',
      ...(original ? [t('Game Default (TAAU)'), t('Frame generation off')] : presetOverrides().length
        ? [upscalingPresetLabel(nvidia, profile.mode)]
        : profile.native ? [`${nvidia ? 'DLSS' : 'FSR'} ${mode}`, t('Frame generation off'), t('{0} effects reduced', String(Object.keys(profile.extra ?? {}).length)), ...(profile.steady ? [t('Steady frame rate')] : [])]
        : [t('{0} {1} + {0} FG 2×', nvidia ? 'DLSS' : 'FSR', mode), ...(nvidia ? [t('Reflex and MFG-Unlocker on')] : [])]),
      t('Textures {0}', formatChoiceLabel(profile.texture)),
      t('Draw distance {0}', profile.draw), t('Crowds and traffic {0}', profile.density),
      t('Motion blur and depth of field {0}', formatChoiceLabel(profile.blur)),
    ].join(' · ')
    return { id: profile.id, label: profile.label, description, launch, settings }
  })
}

// Preserve the player's output size, FPS cap and other independent choices.
// Track them alongside the preset so changing any graphics row also clears it.
function graphicsSnapshot(): string {
  return JSON.stringify([...graphicsTabFields, ...postfxFields, ...upscalingTabFields, ...worldFields, ...advancedEngineFields]
    .map(key => key in state.config.launch ? state.config.launch[key as keyof LaunchOptions] : settingValue(key)))
}

const snapshotKey = 'vodka.graphicsPreset'
let snapshot: string | null = null
function matchesPreset({ launch, settings }: GraphicsPreset): boolean {
  if (state.hardwarePending) return false
  if (!snapshot) {
    try { snapshot = localStorage.getItem(snapshotKey) } catch { /* session only */ }
  }
  return (!snapshot || snapshot === graphicsSnapshot()) &&
    Object.entries(launch).every(([key, value]) => state.config.launch[key as keyof LaunchOptions] === value) &&
    Object.entries(settings).every(([key, value]) => settingValue(key) === value)
}

function applyPreset({ launch, settings }: GraphicsPreset, label: string, whole = false): void {
  const restored: Values = {}
  if (whole && !launch.holdFrameRate && state.config.launch.holdFrameRate) {
    launch = { ...launch, holdFrameRate: false }
    if (settingValue('frame_rate') === '30') restored.frame_rate = 'default'
    if (settingValue('frame_warp') === 'on') restored.frame_warp = 'default'
  }
  if (Object.keys(launch).length) {
    Object.assign(state.config.launch, launch)
    void saveConfig().catch(() => undefined) // saveConfig reports the error.
  }
  // Leaving an FPS preset restores the effects it reduced. Values the player
  // chose, which differ from the preset's, stay.
  for (const [key, value] of whole ? Object.entries(lowest) : []) {
    if (!(key in settings) && settingValue(key) === value) restored[key] = 'default'
  }
  for (const [key, value] of Object.entries({ ...restored, ...settings })) {
    state.pendingSettingWrites[key] = value
    if (value === 'default') delete state.values[key]
    else state.values[key] = value
  }
  void flushSettingWrites(label)
}

function applyGraphicsPreset(id: string): void {
  const preset = graphicsPresets().find(item => item.id === id)
  if (!preset || state.hardwarePending) return
  applyPreset(preset, presetOverrides().length ? preset.description : t(preset.label), true)
  snapshot = graphicsSnapshot()
  try { localStorage.setItem(snapshotKey, snapshot) } catch { /* session only */ }
  views.refreshSettingsViewPreservingFocus()
}

function upscalingPresetLabel(nvidia: boolean, mode = 'quality'): string {
  const overrides = presetOverrides()
  if (overrides.length) {
    const { settings } = upscalingPreset(nvidia, mode)
    const applied = ['upscaler', 'upscaler_mode', 'frame_generator', 'frame_generation']
      .filter(key => key in settings)
      .map(key => t('{0}: {1}', t(state.definitions.get(key)?.label ?? key), formatChoiceLabel(settings[key])))
    if (nvidia) applied.push(t('Reflex and MFG-Unlocker on'))
    const excluded = overrides.map(([key, value]) =>
      t('{0}: {1}', t(state.definitions.get(key)?.label ?? key), formatChoiceLabel(value)))
    return [...applied, t('Unchanged by preset · {0}', excluded.join(', '))].join(' · ')
  }
  return nvidia ? t('DLSS Quality + DLSS FG 2× + Reflex + MFG-Unlocker') : t('FSR Quality + FSR FG 2×')
}

// The Settings shortcut changes only upscaling and frame generation.
function applyBestPreset(): void {
  if (state.hardwarePending) return
  const nvidia = isNvidiaGpu()
  applyPreset(upscalingPreset(nvidia, 'quality'), upscalingPresetLabel(nvidia))
  views.refreshSettingsViewPreservingFocus()
}

export { applyBestPreset, applyGraphicsPreset, graphicsPresets, matchesPreset, presetOverrides, upscalingPresetLabel }
