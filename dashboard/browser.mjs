import assert from 'node:assert/strict'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { chromium } from 'playwright'

const backend = process.argv[2] ?? 'local'
assert(['local', 'docker'].includes(backend))
const docker = backend === 'docker'
const binary = resolve(process.env.SANDPORT_BIN || '../target/x86_64-unknown-linux-musl/release/sandport')
const root = await mkdtemp(join(tmpdir(), 'sandport-dashboard-'))
const key = crypto.randomUUID()
const password = crypto.randomUUID()
const env = { PATH: process.env.PATH, HOME: root, SANDPORT_KEY: key }
const shots = process.env.DASHBOARD_TEST_SCREENSHOTS

function address() {
  const temp = Bun.listen({ hostname: '127.0.0.1', port: 0, socket: { data() {} } })
  const addr = '127.0.0.1:' + temp.port
  temp.stop(true)
  return addr
}

async function ready(child, url) {
  for (let i = 0; i < 200; i++) {
    if (child.exitCode != null) break
    if (await fetch(url).then(r => r.ok).catch(() => false)) return
    await Bun.sleep(50)
  }
  throw new Error('Failed to start ' + url)
}

const host = address()
const origin = 'http://' + host
const headers = { Authorization: 'Bearer ' + key }
async function api(path, method = 'GET', data) {
  const res = await fetch(origin + '/v1/' + path, {
    method, headers, body: typeof data === 'string' ? data : JSON.stringify(data),
  })
  assert(res.ok, method + ' ' + path + ' failed with ' + res.status)
  return res.json()
}

async function seed() {
  if (docker) {
    await api('volumes', 'POST', { name: 'project-files' })
    await api('volumes', 'POST', { name: 'build-cache', type: 'block' })
    await api('volumes/project-files/files/content?path=/notes.txt&mode=640', 'PUT', 'Volume notes')
  }
  const names = ['docs-preview', 'data-import']
  if (shots) names.push('api-staging', 'notebook', 'release-check', 'web-preview')
  for (const [i, name] of names.entries()) {
    const row = await api('sandboxes', 'POST', {
      name, ttl_seconds: 900,
      ...docker && { cpu: 1 + i % 2, ram_mb: 512 * (i + 1) },
      ...docker && !i && { volumes: { '/project': { volume: 'project-files', share: 'node' } } },
      ...docker && i % 2 === 0 && { expose: [{ port: 3000 + i }] },
    })
    const sandbox = 'sandboxes/' + row.id
    if (!i) {
      await api(sandbox + '/files?path=/workspace/hello.txt&mode=600', 'PUT', 'Workspace notes')
      await api(sandbox + '/files?path=/workspace/empty.txt', 'PUT', '')
      await api(sandbox + '/files?path=/workspace/data.bin', 'PUT', 'binary\0data')
      await api(sandbox + '/files?path=/workspace/large.txt', 'PUT', 'a'.repeat(262145))
      await api(sandbox + '/files?path=/workspace/lines.txt', 'PUT', '\ufeffone\r\ntwo\r\n')
      await api(sandbox + '/processes', 'POST', { cmd: ['echo', 'worker-ready'] })
    }
    if (i % 3 === 1) await api(sandbox + '/stop', 'POST')
  }
}

async function fileContents(path) {
  const res = await fetch(origin + '/v1/' + path, { headers })
  assert.equal(res.status, 200)
  return new TextDecoder('utf-8', { ignoreBOM: true }).decode(await res.arrayBuffer())
}

async function terminal(page, sandbox, checkView) {
  const button = name => page.getByRole('button', { name, exact: true })
  const terminalText = async value => page.waitForFunction(expected =>
    document.querySelector('.xterm-rows')?.textContent.replace(/\s/g, '').includes(expected), value)
  const command = async cmd => {
    await page.locator('.xterm-helper-textarea').focus()
    await page.keyboard.type(cmd)
    await page.keyboard.press('Enter')
  }
  const sockets = []
  page.on('websocket', ws => sockets.push(ws))
  await page.getByRole('tab', { name: 'Terminal', exact: true }).click()
  await button('Connect').waitFor()
  assert.equal(sockets.length, 0)
  await button('Connect').click()
  await page.getByText(/^Connected · /).waitFor()
  assert.equal(sockets.length, 1)
  assert.equal(sockets[0].url(), page.url().replace(/^http/, 'ws').split('#')[0] + 'api/v1/' + sandbox + '/terminal')
  await command('pwd')
  await terminalText('/workspace')
  await command('cat hello.txt')
  await terminalText('Readyforpreview')
  await command('stty size')
  const status = page.getByRole('status', { name: 'Terminal connection' })
  const size = async () => (await status.innerText()).match(/(\d+)×(\d+)/)
  const [, cols, rows] = await size()
  await terminalText(rows + cols)
  await checkView('terminal')
  await page.setViewportSize({ width: 390, height: 844 })
  await status.filter({ hasNotText: cols + '×' }).waitFor()
  const [, mobileCols, mobileRows] = await size()
  assert(Number(mobileCols) < Number(cols))
  await command('stty size')
  await terminalText(mobileRows + mobileCols)
  await page.getByRole('toolbar', { name: 'Terminal keys' }).waitFor()
  await page.getByRole('toolbar', { name: 'Arrow keys' }).waitFor()
  await checkView('mobile-terminal')
  await button('Disconnect').click()
  await button('Reconnect').click()
  await page.getByText(/^Connected · /).waitFor()
  await command('exit')
  await button('Reconnect').waitFor()
  await page.setViewportSize({ width: 1440, height: 900 })
  for (let i = 0; i < 80; i++) {
    const { procs } = await api(sandbox + '/processes')
    if (!procs.some(p => p.pty && p.running)) return
    await Bun.sleep(50)
  }
  assert.fail('Terminal process still running after disconnection')
}

async function browse(page, url) {
  const errors = []
  page.setDefaultTimeout(12_000)
  page.on('pageerror', e => errors.push(e.message))
  page.on('request', req => {
    if (req.url().startsWith('data:')) return
    if (new URL(req.url()).origin !== url || req.headers().authorization) errors.push('Unexpected browser request')
  })
  const button = name => page.getByRole('button', { name, exact: true })
  const link = name => page.getByRole('link', { name, exact: true })
  const tab = name => page.getByRole('tab', { name, exact: true })
  const primary = page.getByRole('navigation', { name: 'Primary' })
  const nav = async name => {
    const mobile = await button('Open navigation').isVisible()
    if (mobile) await button('Open navigation').click()
    await primary.getByRole('link', { name }).click()
    if (mobile) await primary.waitFor({ state: 'hidden' })
  }
  const text = s => page.getByText(s, { exact: true }).first().waitFor()
  const checkView = async name => {
    await page.evaluate(() => document.fonts.ready)
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'Overflow on ' + name)
    assert(await page.locator('nav:visible, [role=tablist]:visible').evaluateAll(els => els.every(el => el.scrollWidth <= el.clientWidth)), 'Navigation clipped on ' + name)
    if (name.endsWith('inventory') || name === 'mobile') {
      const table = page.getByRole('table')
      assert(await table.evaluate(el => el.getBoundingClientRect().right <= innerWidth), 'Inventory columns clipped on ' + name)
    }
    assert(!(await page.content()).includes(key))
    if (shots) {
      await page.locator('[data-toast-title]').first().waitFor({ state: 'hidden' })
      await page.evaluate(() => window.scrollTo(0, 0))
      await page.screenshot({ path: join(shots, name + '.png'), animations: 'disabled', fullPage: !['editor', 'mobile-editor', 'mobile-navigation', 'confirmation'].includes(name) })
    }
  }

  await page.goto(url)
  const login = page.locator('input[name=password]')
  await login.waitFor()
  assert.equal(await login.inputValue(), '')
  await checkView('sign-in')
  await login.fill('wrong')
  assert.equal(await button('Sign in').getAttribute('data-kumo-component'), 'Button')
  assert(await button('Sign in').evaluate(el => parseFloat(getComputedStyle(el).borderRadius) > 0))
  await button('Show password').click()
  assert.equal(await login.getAttribute('type'), 'text')
  await button('Hide password').click()
  assert.equal(await login.getAttribute('type'), 'password')
  await button('Sign in').click()
  await page.getByRole('alert').waitFor()
  await login.fill(password)
  await button('Sign in').click()
  await link('docs-preview').waitFor()
  assert((await page.context().cookies()).some(c => c.httpOnly && c.sameSite === 'Strict'))
  await page.reload()
  await link('data-import').waitFor()
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write'], { origin: url })
  const badgeColor = () => page.locator('[data-kumo-component="Badge"]').filter({ hasText: /^Running$/ }).first()
    .evaluate(el => getComputedStyle(el).backgroundColor)
  const lightBadge = await badgeColor()
  assert(await primary.locator('[data-kumo-component="Sidebar"]').count() >= 4)
  assert.equal(await button('Copy sandbox ID').first().getAttribute('data-kumo-component'), 'InlineCopyText')
  await checkView('inventory')
  const copyId = button('Copy sandbox ID').first()
  const id = await copyId.getAttribute('title')
  await copyId.click()
  await button('Copied').waitFor()
  assert.equal(await page.evaluate(() => navigator.clipboard.readText()), id)
  assert(!page.url().includes('/sandboxes/'))
  await page.setViewportSize({ width: 768, height: 1024 })
  await checkView('tablet-inventory')
  await page.setViewportSize({ width: 1024, height: 768 })
  await checkView('narrow-inventory')
  await page.setViewportSize({ width: 390, height: 844 })
  await button('Copied').waitFor({ state: 'hidden' })
  await checkView('mobile')
  await button('Open navigation').click()
  await primary.waitFor()
  assert(await button('Sign out').locator('svg').isVisible())
  await checkView('mobile-navigation')
  await button('Close navigation').click()
  await primary.waitFor({ state: 'hidden' })
  await page.getByRole('tab', { name: /^Stopped/ }).click()
  await link('docs-preview').waitFor({ state: 'hidden' })
  await link('data-import').waitFor()
  await page.getByRole('tab', { name: /^All/ }).click()
  await link('docs-preview').waitFor()
  await nav('System')
  await page.getByText(/^sqlite$/i).waitFor()
  await checkView('mobile-system')
  await nav('Sandboxes')
  await page.setViewportSize({ width: 1440, height: 900 })
  const search = page.getByRole('searchbox')
  await search.fill('docs-')
  await link('data-import').waitFor({ state: 'hidden' })
  await link('docs-preview').click()
  await text('Configuration')
  const sandbox = 'sandboxes/' + (await api('sandboxes')).find(b => b.name === 'docs-preview').id
  assert(page.url().endsWith('/' + sandbox))
  await button('Use dark theme').click()
  await page.getByText(/Live · every 5 s/).waitFor()
  assert.equal(await page.locator('html').getAttribute('data-mode'), 'dark')
  assert.notEqual(await badgeColor(), lightBadge)
  if (docker) {
    await page.locator('main canvas').nth(1).waitFor({ timeout: 20_000 })
    assert.equal(await page.locator('main canvas:visible').count(), 2)
  }
  if (shots && docker) {
    // Let the chart's canvas finish drawing before taking the static preview.
    await page.waitForTimeout(1200)
  }
  await checkView('sandbox')
  await page.setViewportSize({ width: 390, height: 844 })
  await checkView('mobile-sandbox')
  await page.setViewportSize({ width: 768, height: 1024 })
  await checkView('tablet-sandbox')
  await page.setViewportSize({ width: 1440, height: 900 })
  await button('Use light theme').click()
  await tab('Files').click()
  await text('hello.txt')
  await page.getByText('hello.txt', { exact: true }).first().click()
  await text('Workspace notes')
  await checkView('files')
  await page.setViewportSize({ width: 390, height: 844 })
  await checkView('mobile-files')
  await page.setViewportSize({ width: 1440, height: 900 })
  const editor = page.getByRole('textbox', { name: 'File contents' })
  const openEditor = async () => {
    await button('Edit file').click()
    await editor.waitFor()
  }
  const hello = sandbox + '/files?path=/workspace/hello.txt'
  await openEditor()
  assert.equal(await editor.inputValue(), 'Workspace notes')
  await editor.fill('Ready for preview\n\nCheck the new session in the terminal.\n')
  await page.goBack()
  await button('Discard').waitFor()
  await page.getByRole('dialog', { name: 'Discard unsaved changes?' }).getByRole('button', { name: 'Cancel' }).click()
  await button('Discard').waitFor({ state: 'hidden' })
  assert(page.url().endsWith('/files'))
  assert((await editor.inputValue()).startsWith('Ready for preview'))
  await editor.press('Escape')
  await button('Discard').waitFor()
  await page.keyboard.press('Escape')
  await button('Discard').waitFor({ state: 'hidden' })
  assert((await editor.inputValue()).startsWith('Ready for preview'))
  await checkView('editor')
  assert(await page.getByRole('dialog', { name: 'Edit hello.txt' }).getByRole('textbox', { name: 'File contents' }).isVisible())
  await editor.press('Control+s')
  await page.locator('[data-toast-title]').filter({ hasText: 'Saved hello.txt' }).waitFor()
  await editor.waitFor({ state: 'hidden' })
  assert.equal(await fileContents(hello), 'Ready for preview\n\nCheck the new session in the terminal.\n')
  assert.equal((await api(sandbox + '/files/stat?path=/workspace/hello.txt')).mode, 0o600)
  await button('empty.txt').click()
  await openEditor()
  await editor.fill('New content')
  await button('Save').click()
  await editor.waitFor({ state: 'hidden' })
  assert.equal(await fileContents(sandbox + '/files?path=/workspace/empty.txt'), 'New content')
  await button('lines.txt').click()
  await openEditor()
  await editor.fill('one\nthree\n')
  await button('Save').click()
  await editor.waitFor({ state: 'hidden' })
  const lines = sandbox + '/files?path=/workspace/lines.txt'
  assert.equal(await fileContents(lines), '\ufeffone\r\nthree\r\n')
  await openEditor()
  await editor.fill('Draft')
  await api(lines, 'PUT', 'Other writer')
  const conflict = page.waitForResponse(r => r.request().method() === 'PUT' && r.status() === 412)
  await button('Save').click()
  await conflict
  assert.equal(await editor.inputValue(), 'Draft')
  assert.equal(await fileContents(lines), 'Other writer')
  await button('Load latest').click()
  await button('Discard').click()
  await button('Discard').waitFor({ state: 'hidden' })
  await editor.waitFor()
  assert.equal(await editor.inputValue(), 'Other writer')
  await button('Cancel').click()
  await button('data.bin').click()
  await page.getByText(/Binary file/).waitFor()
  assert(!await button('Edit file').isVisible())
  await button('large.txt').click()
  await page.getByText(/Showing the first/).waitFor()
  assert(!await button('Edit file').isVisible())
  await button('Use dark theme').click()
  await terminal(page, sandbox, checkView)
  await button('Use light theme').click()
  await tab('Processes').click()
  await page.getByRole('button', { name: /worker-ready/ }).click()
  await text('worker-ready')
  await checkView('processes')
  await tab('Logs').click()
  await text(docker ? 'No output yet.' : 'Container logs are not available')
  await checkView('logs')
  await button('Stop').click()
  const stop = page.getByRole('dialog', { name: 'Stop sandbox?' })
  await stop.getByRole('button', { name: 'Stop', exact: true }).click()
  await stop.waitFor({ state: 'hidden' })
  await button('Start').click()
  await button('Stop').waitFor()
  await tab('Files').click()
  await button('hello.txt').click()
  await openEditor()
  await editor.fill('Unsaved draft')
  await api(sandbox + '/stop', 'POST')
  await page.getByText(/The sandbox stopped/).waitFor()
  assert.equal(await editor.inputValue(), 'Unsaved draft')
  assert(await button('Save').isDisabled())
  await button('Cancel').click()
  await button('Discard').click()
  await button('Start').click()
  await button('Stop').waitFor()
  await nav('Templates')
  await page.getByRole('button', { name: /default/ }).first().click()
  await text('Build log')
  await checkView('templates')
  await nav('Volumes')
  if (docker) {
    const allVolumes = await fetch(origin + '/v1/volumes', { headers })
    if (allVolumes.ok) await page.getByRole('button', { name: /build-cache/ }).waitFor()
    else {
      assert.equal(allVolumes.status, 400)
      await text('Mounted volumes only.')
      await page.getByPlaceholder('Open by name').fill('build-cache')
      await button('Open').click()
      await page.getByRole('heading', { name: 'build-cache' }).waitFor()
    }
    await page.getByRole('button', { name: /project-files/ }).first().click()
    await button('Measure').click()
    await page.getByText(/12 B · 1 files? · 0 folders/).waitFor()
    await page.getByRole('button', { name: /notes.txt/ }).click()
    await text('Volume notes')
    await checkView('volume')
    await page.setViewportSize({ width: 390, height: 844 })
    await checkView('mobile-volume')
    await openEditor()
    await editor.fill('Updated volume notes')
    assert.equal(await editor.inputValue(), 'Updated volume notes')
    await checkView('mobile-editor')
    await button('Save').click()
    await editor.waitFor({ state: 'hidden' })
    await text('Updated volume notes')
    assert.equal(await fileContents('volumes/project-files/files/content?path=/notes.txt'), 'Updated volume notes')
    assert.equal((await api('volumes/project-files/files/stat?path=/notes.txt')).mode, 0o640)
    await page.setViewportSize({ width: 1440, height: 900 })
    await page.getByRole('tab', { name: 'History' }).click()
    await button('Browse files').first().click()
    await page.getByRole('button', { name: /notes.txt/ }).click()
    await text('Updated volume notes')
    assert(!await button('Edit file').isVisible())
    await button('Back to live files').click()
    await page.getByRole('tab', { name: 'Mounts' }).click()
    await text('/project')
    await button('New volume').click()
    await page.getByRole('textbox', { name: /^Name/ }).fill('new-drive')
    await page.getByText('Private workspace', { exact: true }).click()
    assert(await page.getByRole('radio', { name: /Private workspace/ }).isChecked())
    await page.getByText('Shared files', { exact: true }).click()
    assert(await page.getByRole('radio', { name: /Shared files/ }).isChecked())
    await button('Create volume').click()
    await button('Create').click()
    await page.getByRole('heading', { name: 'new-drive' }).waitFor()
    assert.equal((await api('volumes/new-drive')).type, 'sharedfs')
  } else await page.getByText(/Volumes are not available on this server/).waitFor()
  await nav('System')
  await page.getByRole('heading', { name: 'System' }).waitFor()
  await page.getByText(/^sqlite$/i).waitFor()
  await checkView('system')
  await nav('Sandboxes')
  await link('New sandbox').first().click()
  const name = page.getByPlaceholder('my-sandbox')
  await name.fill('bad name')
  await text('Lowercase letters, digits and inner hyphens, up to 63 characters.')
  await name.fill('browser-test')
  await page.getByText('Persistent', { exact: true }).click()
  assert(await page.getByRole('radio', { name: /Persistent/ }).isChecked())
  await text('Keeps running until stopped.')
  await page.getByText('Ephemeral', { exact: true }).click()
  assert(await page.getByRole('radio', { name: /Ephemeral/ }).isChecked())
  const offline = page.getByRole('checkbox', { name: 'Block outbound internet access' })
  await offline.click()
  await text('Commands inside the sandbox will not reach the internet.')
  await offline.click()
  if (docker) {
    const template = page.getByRole('combobox', { name: /Template/ })
    await template.click()
    await page.getByRole('option', { name: 'default', exact: true }).click()
    await template.click()
    await page.getByRole('option', { name: 'Server default' }).click()
    await page.setViewportSize({ width: 390, height: 844 })
    await button('Add volume mount').click()
    await checkView('mobile-create')
    await button('Remove mount').click()
    await page.setViewportSize({ width: 1440, height: 900 })
  }
  await checkView('create')
  await page.setViewportSize({ width: 1024, height: 768 })
  await checkView('tablet-create')
  await page.setViewportSize({ width: 1440, height: 900 })
  // Drop the reply after a successful creation and retry the unchanged form.
  await page.route('**/api/v1/sandboxes', async route => {
    const response = await route.fetch()
    assert.equal(response.status(), 201)
    await route.abort()
  }, { times: 1 })
  await button('Create sandbox').click()
  await page.getByRole('alert').waitFor()
  await button('Create sandbox').click()
  await page.getByRole('heading', { name: 'browser-test', exact: true }).waitFor()
  assert.equal((await api('sandboxes')).filter(s => s.name === 'browser-test').length, 1)
  await nav('Sandboxes')
  await link('data-import').click()
  await button('Delete sandbox').click()
  const dialog = page.getByRole('dialog', { name: 'Delete sandbox?' })
  const confirm = dialog.getByRole('button', { name: 'Delete sandbox' })
  assert(await confirm.isDisabled())
  await dialog.getByRole('textbox').fill('data-import')
  await checkView('confirmation')
  await dialog.getByRole('button', { name: 'Cancel' }).click()
  await dialog.waitFor({ state: 'hidden' })
  await button('Delete sandbox').click()
  assert(await confirm.isDisabled())
  assert.equal(await dialog.getByRole('textbox').inputValue(), '')
  await dialog.getByRole('textbox').fill('data-import')
  await confirm.click()
  await link('docs-preview').waitFor()
  assert(!(await api('sandboxes')).some(s => s.name === 'data-import'))
  const second = await page.context().newPage()
  await second.goto(url + '#/' + sandbox + '/terminal')
  const ws = second.waitForEvent('websocket')
  await second.getByRole('button', { name: 'Connect', exact: true }).click()
  await second.getByText(/^Connected · /).waitFor()
  const closed = (await ws).waitForEvent('close', { timeout: 5000 })
  await button('Sign out').click()
  await closed
  await second.close()
  await login.waitFor()
  await page.reload()
  await login.waitFor()
  assert.deepEqual(errors, [])
}

let server, dashboard, browser
try {
  const args = docker ? ['--max-cpu', '16', '--max-memory-mb', '24576', '--volume-quota', '1073741824'] : []
  server = Bun.spawn([binary, '--backend', backend, '--listen', host, '--data', join(root, 'state'), ...args], { env })
  await ready(server, origin + '/healthz')
  await seed()
  const listen = address()
  const image = process.env.DASHBOARD_TEST_IMAGE
  const command = image ? [
    'docker', 'run', '--pull=never', '--rm', '--network', 'host', '--read-only', '--cap-drop', 'ALL',
    '--security-opt', 'no-new-privileges', '-e', 'SANDPORT_URL', '-e', 'SANDPORT_KEY',
    '-e', 'DASHBOARD_LISTEN', '-e', 'DASHBOARD_PASSWORD', image,
  ] : ['./server/target/release/sandport-dashboard']
  dashboard = Bun.spawn(command, {
    env: { ...env, SANDPORT_URL: origin, DASHBOARD_LISTEN: listen, DASHBOARD_PASSWORD: password, DASHBOARD_DIST: resolve('dist') },
  })
  const url = 'http://' + listen
  await ready(dashboard, url)
  browser = await chromium.launch()
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 }, colorScheme: 'light' })
  await browse(await context.newPage(), url)
  console.log('Dashboard browser checks passed on', backend)
} finally {
  await browser?.close()
  dashboard?.kill()
  await dashboard?.exited
  try {
    if (server && server.exitCode == null) {
      for (const s of await api('sandboxes')) await api('sandboxes/' + s.id, 'DELETE')
    }
  } finally {
    server?.kill()
    await server?.exited
  }
  await rm(root, { force: true, recursive: true })
}
