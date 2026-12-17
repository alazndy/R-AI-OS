import { expect, test } from 'claude-code/testing'

const BAND = { plugin: 'raios-inbox', component: 'AbovePrompt', props: { hasSurvey: false, isCollapsed: false, isWorking: false, maxRows: 10, bodyColumns: 100, scroll: { offset: 0, bodyRows: 10 }, view: {} } } as const

const row = { id: 'h1', from_agent: 'codex_kaira', to_agent: 'claude_kaira', delivery_status: 'pending', user_status: null, message: 'GOAL: fix it' }

test('lists a waiting handoff and sends a message', async ($, on) => {
  const calls: string[][] = []
  on('command.register', () => ({ value: { command: 'inbox' } }))
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  const env: Record<string, string> = { RAIOS_WRAPPER_AGENT: 'claude_kaira', RAIOS_WRAPPER_PROJECT_PATH: '/p/app', CLAUDE_CONFIG_DIR: '/h/.claude-work', HOME: '/h', TMUX_PANE: '%1' }
  on('env.get', (_, e) => ({ value: env[e.name] }))
  on('process.run', (_, e) => {
    calls.push([...e.argv])

    return { value: { exitCode: 0, stdout: e.argv[0] === 'find' ? '/h/.claude/settings.json\n/h/.claude-work/settings.json\n' : e.argv[0] === 'which' ? '/bin/codex\n' : e.argv.includes('list') ? JSON.stringify([row]) : e.argv.includes('handoff') ? '{"approval_id":"h2"}' : '', stderr: '', isStdoutTruncated: false, isStderrTruncated: false } }
  })

  await $.session.start({ cwd: '/p/app', surface: 'terminal', isInteractive: true })
  const ui = await $.ui.mount({ ...BAND, surface: 'terminal' })
  expect(await ui.find({ type: 'Text', text: /fix it/ })).toBeDefined()

  // Both accounts and the installed agent; codex's absent peers are not listed.
  expect(await ui.find({ type: 'Button', text: /p-claude/ })).toBeDefined()
  expect(await ui.find({ type: 'Button', text: /a-claude|claude:work/ })).toBeDefined()
  expect(await ui.find({ type: 'Button', text: /codex/ })).toBeDefined()
  expect(await ui.find({ type: 'Button', text: /opencode/ })).toBeUndefined()

  await ui.press({ key: 'to-claude:default' })
  await ui.input({ key: 'message-0', text: '-n hello', kind: 'submit' })
  expect(calls.some(c => c.includes('--msg=-n hello') && c.includes('--to=claude-kaira') && c.includes('--account=default'))).toBe(true)
  await ui.press({ key: 'open' })
  expect(calls.some(c => c[1] === 'send-keys' && c.includes('CLAUDE_CONFIG_DIR=$HOME/.claude raios run claude'))).toBe(true)

  // The button sends what was typed, then opens the agent.
  calls.length = 0
  await ui.input({ key: 'message-1', text: 'and open', kind: 'change' })
  await ui.press({ key: 'send-open' })
  const at = (word: string) => calls.findIndex(c => c.includes(word))
  expect(at('--msg=and open') >= 0 && at('send-keys') > at('--msg=and open')).toBe(true)
  await ui.unmount()
})
