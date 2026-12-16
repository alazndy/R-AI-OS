import { expect, test } from 'claude-code/testing'

const PANE = {
  plugin: 'raios-inbox',
  component: 'Pane',
  requestId: 'raios-inbox',
  props: { title: 'Handoff', isFocused: false, bodyColumns: 50, placement: 'dock', scroll: { offset: 0, bodyRows: 30 }, view: {} },
} as const

const row = { id: 'h1', from_agent: 'codex_kaira', to_agent: 'claude_kaira', delivery_status: 'pending', user_status: null, message: 'GOAL: fix it' }

test('lists a waiting handoff and sends a message', async ($, on) => {
  const calls: string[][] = []
  on('command.register', () => ({ value: { command: 'inbox' } }))
  on('ui.open', () => ({ value: { isPlaced: true } }))
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  const env: Record<string, string> = { RAIOS_WRAPPER_AGENT: 'claude_kaira', RAIOS_WRAPPER_PROJECT_PATH: '/p/app', CLAUDE_CONFIG_DIR: '/h/.claude-work', HOME: '/h' }
  on('env.get', (_, e) => ({ value: env[e.name] }))
  on('process.run', (_, e) => {
    calls.push([...e.argv])

    return { value: { exitCode: 0, stdout: e.argv[0] === 'find' ? '/h/.claude/settings.json\n/h/.claude-work/settings.json\n' : e.argv[0] === 'which' ? '/bin/codex\n' : e.argv.includes('list') ? JSON.stringify([row]) : '', stderr: '', isStdoutTruncated: false, isStderrTruncated: false } }
  })

  await $.session.start({ cwd: '/p/app', surface: 'terminal', isInteractive: true })
  await $.command.run({ command: 'inbox', args: '', origin: { kind: 'user' }, presentation: 'transcript' } as never)
  const ui = await $.ui.mount({ ...PANE, surface: 'terminal' })
  expect((await ui.find({ type: 'Text', text: /fix it/ }))?.text).toBe('codex_kaira: fix it')

  // The other account and the installed agent, never oneself.
  expect(await ui.find({ type: 'Button', text: /claude:default/ })).toBeDefined()
  expect(await ui.find({ type: 'Button', text: /codex/ })).toBeDefined()
  expect(await ui.find({ type: 'Button', text: /opencode|claude:work/ })).toBeUndefined()

  await ui.press({ key: 'to-claude:default' })
  await ui.input({ key: 'message-0', text: '-n hello', kind: 'submit' })
  expect(calls.some(c => c.includes('--msg=-n hello') && c.includes('--to=claude-kaira') && c.includes('--account=default'))).toBe(true)
  await ui.unmount()
})
