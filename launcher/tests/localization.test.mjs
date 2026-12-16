import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { registerHooks } from 'node:module'
import test from 'node:test'
import ts from 'typescript'
import { allowsNative, renderDimensions, segmentedTitleControls, advancedGroups, runtimeHighlights, graphicsTabFields, friendlyDescriptions, perfPresets, activePerfPreset } from '../src/controls.ts'
import { getLanguage, LAUNCHER_LANGUAGES, setLanguage, systemLocale, t } from '../src/i18n.ts'

// Resolve the extensionless imports that Vite normally handles.
registerHooks({
  resolve(specifier, context, next) {
    return next(specifier.startsWith('./locales/') || specifier === './i18n' ? specifier + '.ts' : specifier, context)
  },
})
const { backendText } = await import('../src/backend-text.ts')
const read = file => readFileSync(new URL(file, import.meta.url), 'utf8')
const languages = LAUNCHER_LANGUAGES.map(([code]) => code).filter(code => !['en', 'auto'].includes(code))
globalThis.document = { documentElement: {} }

test('Windows display language, regional aliases and manual overrides', async () => {
  for (const [tag, expected] of [
    ['ar-SA', 'ar'], ['es_MX', 'es'], ['pt-PT', 'pt-BR'], ['zh-SG', 'zh-CN'],
    ['zh-HK', 'zh-TW'], ['zh-Hans-HK', 'zh-CN'], ['zh-Hant', 'zh-TW'], ['xx', 'en'],
  ]) assert.equal(systemLocale([tag]), expected)
  assert.equal(systemLocale(['?', 'ko-KR']), 'ko')
  assert.equal(await setLanguage('auto', 'ar-EG'), 'auto')
  assert.deepEqual(document.documentElement, { lang: 'ar', dir: 'rtl' })
  assert.match(t('Play'), /\p{Script=Arabic}/u)
  assert.match(t('Missing: {0}', 'abc.ini'), /\u2068abc.ini\u2069/)
  await setLanguage('en', 'ar-EG')
  assert.deepEqual(document.documentElement, { lang: 'en', dir: 'ltr' })
  assert.equal(t('Play'), 'Play')
  await Promise.all([setLanguage('fr', null), setLanguage('de', null)])
  assert.equal(getLanguage(), 'de')
  assert.equal(t('toString'), 'toString')
})

test('Game Default labels only the upscaler and preserves the saved off value', () => {
  const button = key => segmentedTitleControls[key].find(option => option.value === 'off')
  assert.equal(button('upscaler').label, 'Game Default (TAAU)')
  assert.equal(button('reflex').label, 'Off')
  assert.equal(renderDimensions('series-s', 'default', 'native', button('upscaler').value, true), '')
})

test('Frame Warp is on the Graphics tab as Off / On (Experimental) and saves the runtime keys', () => {
  assert.ok(graphicsTabFields.includes('frame_warp'))
  assert.ok(graphicsTabFields.indexOf('frame_warp') > graphicsTabFields.indexOf('reflex'))
  const options = segmentedTitleControls.frame_warp
  assert.deepEqual(options.map(option => option.label), ['Off', 'On (Experimental)'])
  // `default` (no line in settings.ini) and a saved `off` both read as Off; On saves `on`,
  // which the runtime's Frame Warp parser accepts.
  assert.deepEqual(options[0].matches, ['default', 'off'])
  assert.equal(options[1].value, 'on')
  assert.match(friendlyDescriptions.frame_warp, /nvngx_latewarp\.dll/)
  assert.match(read('../../crates/larp-game/src/settings.rs'), /key: "frame_warp"[\s\S]*?choices: &\[c\("off", 0\.0\), c\("on", 1\.0\)\]/)
})

test('performance presets touch performance knobs only, and an unset settings.ini is Balanced', () => {
  const knobs = new Set(['frame_rate_match', 'frame_generation', 'reflex'])
  for (const preset of Object.values(perfPresets)) {
    for (const [key, value] of Object.entries(preset)) {
      assert.ok(knobs.has(key), key)
      assert.ok(segmentedTitleControls[key].some(opt => opt.value === value || opt.matches?.includes(value)), `${key}=${value}`)
    }
  }
  assert.equal(activePerfPreset(() => undefined), 'balanced')
  assert.equal(segmentedTitleControls.image_boost, undefined)
  assert.equal(activePerfPreset(key => ({ frame_rate_match: 'off', image_boost: 'on' })[key]), 'balanced')
  for (const id of Object.keys(perfPresets)) assert.equal(activePerfPreset(key => perfPresets[id][key]), id)
  assert.equal(activePerfPreset(key => (key === 'reflex' ? 'off' : undefined)), null)
})

test('Series S native mode matches supported DLSS output sizes', () => {
  for (const mode of ['dlss', 'default']) {
    for (const size of ['default', '1280x720', '1280x800', '1664x936', '1680x1050', '1920x1080', '1920x1200', '2560x1440']) assert.ok(allowsNative('series-s', size, mode, true))
    for (const size of ['2560x1600', '3840x2160', '3840x2400', 'unknown']) assert.ok(!allowsNative('series-s', size, mode, true))
  }
  for (const mode of ['fsr', 'xess', 'off']) assert.ok(!allowsNative('series-s', '1280x720', mode, true))
  assert.ok(!allowsNative('series-s', '1280x720', 'default', false))
  assert.ok(allowsNative('series-x', '3840x2160', 'dlss', true))
})

test('DLSS preview follows the output resolution on both profiles', () => {
  for (const profile of ['series-s', 'series-x']) {
    for (const [mode, size] of Object.entries({
      native: '1920×1080', 'ultra quality': '1472×832', quality: '1280×720',
      balanced: '1120×624', performance: '960×544', 'ultra performance': '640×368', default: '960×544',
    })) assert.equal(renderDimensions(profile, '1920x1080', mode, 'dlss', true), size)
  }
  assert.equal(renderDimensions('series-s', '3440x1440', 'balanced', 'dlss', true), '2000×832')
  assert.equal(renderDimensions('series-s', '2560x1440', 'balanced', 'dlss', true), '1488×832')
  assert.equal(renderDimensions('series-s', 'default', 'native', 'default', true), '1920×1080')
  assert.equal(renderDimensions('series-s', '2560x1440', 'quality', 'dlss', true), '1712×960')
  assert.equal(renderDimensions('series-s', '3840x2160', 'native', 'dlss', true), '2560×1440')
  assert.equal(renderDimensions('series-x', 'default', 'native', 'dlss', true), '3840×2160')
  assert.equal(renderDimensions('series-s', 'default', 'performance', 'fsr', true), '960×544')
  assert.equal(renderDimensions('series-s', 'default', 'performance', 'off', true), '')
})

function requiredMessages() {
  const required = new Set([...advancedGroups, ...Object.values(runtimeHighlights)])
  for (const file of ['main', 'controls', 'palette', 'backend-text']) {
    const root = ts.createSourceFile(file + '.ts', read('../src/' + file + '.ts'), ts.ScriptTarget.Latest, true)
    function scan(node) {
      if (ts.isStringLiteralLike(node)) {
        const p = node.parent
        const call = ts.isCallExpression(p) && ['t', 'tx', 'backendText'].includes(p.expression.getText()) && p.arguments[0] === node
        const field = ts.isPropertyAssignment(p) && p.initializer === node &&
          (/^(label|shortLabel|help|description|placeholder|title|offHint|tagline)$/.test(p.name.getText()) ||
            ['TITLE_CASE', 'friendlyDescriptions'].includes(p.parent.parent.name?.getText()))
        if (call || field || (file === 'backend-text' && ts.isArrayLiteralExpression(p))) required.add(node.text)
      }
      ts.forEachChild(node, scan)
    }
    scan(root)
  }
  for (const match of read('../../crates/larp-game/src/settings.rs').matchAll(/(?:label: |untested\("[^"]+", )"([^"]+)"/g)) required.add(match[1])
  for (const match of read('../src-tauri/src/runtimes.rs').matchAll(/detail: "([^"]+)"/g)) required.add(match[1])
  const brands = /^(?:Xbox|PlayStation|DLSS|XeSS|FSR|RCAS|CAS|NVIDIA Reflex|DAIRI|VODKA|HDR10|Series [XS]|USB|LS|RS|[A-Z]|MB|GB|MiB|GiB|dairi\.exe|vodka\.exe|DAIRI_TRAINER=1)$/
  return [...required].filter(key => /[a-z]/i.test(key) && !brands.test(key))
}

test('catalogs cover launcher controls, messages and runtime descriptions', async () => {
  const required = requiredMessages()
  assert.ok(required.length > 700)
  const tokens = text => (text.match(/\{\d+\}|<\/?[a-z]+>/gi) ?? []).sort()
  for (const code of languages) {
    const catalog = (await import('../src/locales/' + code + '.ts')).default
    assert.deepEqual(required.filter(key => !Object.hasOwn(catalog, key) || !catalog[key].trim()), [], code)
    for (const [source, text] of Object.entries(catalog)) {
      assert.deepEqual(tokens(text), tokens(source), code + ' ' + source)
    }
    await setLanguage(code, null)
    assert.equal(t('Play'), catalog.Play)
    assert.ok(backendText('Custom, up to 42 GB.').includes('42'))
    assert.notEqual(backendText('Custom, up to 42 GB.'), 'Custom, up to 42 GB.')
    assert.equal(backendText('untouched diagnostic 0x1234'), 'untouched diagnostic 0x1234')
  }
})
