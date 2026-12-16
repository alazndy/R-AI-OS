import { atom, read, update } from 'claude-code'
import type { EngineInterface, Register } from 'claude-code'

import type { Inbox, Item } from '../types'

const PANE = 'raios-inbox'
// Binary name to handoff name. Claude is listed per account instead.
const AGENTS = { codex: 'codex', opencode: 'opencode', agy: 'antigravity' }
const inbox = atom(
  { plugin: 'raios-inbox', key: 'inbox' } as const,
  { items: [], to: 'codex', agents: [], note: '', sent: 0 } as Inbox,
  { shape: 'inbox-2' },
)

// The same naming as raios: ~/.claude is `default`, ~/.claude-work is `work`.
function accountName(dir: string) {
  const name = dir.replace(/\/+$/, '').split('/').pop() ?? ''
  if (!name.startsWith('.claude')) return name

  return name.slice('.claude'.length).replace(/^-+/, '') || 'default'
}

async function claudeAccounts($: EngineInterface) {
  const home = await $.env.get('HOME')
  if (!home) return []
  const found = await $.process.run(['find', home, '-maxdepth', '2', '-path', `${home}/.claude*/settings.json`])

  return found.stdout
    .split('\n')
    .filter(Boolean)
    .map(path => accountName(path.slice(0, -'/settings.json'.length)))
    .sort()
}

// Only a `raios run` session has these; `handoffs take` refuses without them.
async function session($: EngineInterface) {
  const agent = await $.env.get('RAIOS_WRAPPER_AGENT')
  const project =
    (await $.env.get('RAIOS_WRAPPER_PROJECT_PATH')) ?? (await $.process.run(['pwd'])).stdout.trim()

  const me = agent ?? 'claude_kaira'
  const config = await $.env.get('CLAUDE_CONFIG_DIR')
  const account = me === 'claude_kaira' ? accountName(config ?? '.claude') : undefined

  return { isWrapped: agent !== undefined, me, account, project }
}

async function raios($: EngineInterface, args: string[], env?: Record<string, string>) {
  const ran = await $.process.run(['raios', ...args], env ? { env } : {})
  if (ran.exitCode !== 0) throw new Error(ran.stderr.trim().slice(0, 200) || 'raios failed')

  return ran.stdout
}

type Row = {
  id: string
  from_agent: string
  to_agent: string
  delivery_status: string
  user_status: string | null
  account: string | null
  message: string
}

// The sender itself (agent and account) is left out.
async function targets($: EngineInterface, me: string, account: string | undefined) {
  const claude = (await claudeAccounts($)).filter(a => a !== account).map(a => `claude:${a}`)
  // `which` exits non-zero when any one is missing; what it printed still counts.
  const found = (await $.process.run(['which', ...Object.keys(AGENTS)])).stdout.split('\n')

  const others = Object.entries(AGENTS)
    .filter(([bin, name]) => `${name}_kaira` !== me && found.some(p => p.endsWith(`/${bin}`)))
    .map(([, name]) => name)

  return [...claude, ...others]
}

async function refresh($: EngineInterface, note = '') {
  let items: Item[] = []
  let agents: string[] = []
  try {
    const { me, account, project } = await session($)
    agents = await targets($, me, account)
    const rows: Row[] = JSON.parse(await raios($, ['--json', 'handoffs', 'list', '--project', project]))
    items = rows
      // "approved" with a user_status is closed; without one the list cannot tell
      // delivered from owner-approved, so only queued rows are shown.
      .filter(r => r.to_agent === me && r.delivery_status === 'pending' && !r.user_status)
      .filter(r => !r.account || r.account === account)
      .map(r => ({
        id: r.id,
        from: r.from_agent,
        goal: (r.message.split('\n')[0] ?? '').replace(/^GOAL:\s*/, '').slice(0, 120),
      }))
  } catch (error) {
    note = String(error)
  }
  await update($, inbox, s => ({ ...s, items, agents, note, to: agents.includes(s.to) ? s.to : (agents[0] ?? '') }))
}

async function take($: EngineInterface, id: string) {
  try {
    const text = await raios($, ['handoffs', 'take', id])
    await refresh($, 'Alındı.')
    void $.prompt.submit({ text: `The user accepted this handoff in /inbox. Work on it.\n\n${text}` })
  } catch (error) {
    await refresh($, String(error))
  }
}

async function reject($: EngineInterface, id: string) {
  try {
    await raios($, ['handoffs', 'remove', id])
    await refresh($, 'Reddedildi.')
  } catch (error) {
    await refresh($, String(error))
  }
}

async function send($: EngineInterface, message: string) {
  if (message.trim() === '') return
  try {
    const { me, project } = await session($)
    const { to } = await read($, inbox)
    const [agent, toAccount] = to.split(':')
    const account = toAccount ? [`--account=${toAccount}`] : []
    await raios($, ['handoff', `--to=${agent}-kaira`, ...account, '--status=success', `--msg=${message}`, `--project=${project}`], {
      RAIOS_AGENT_IDENTITY: me,
    })
    await update($, inbox, s => ({ ...s, sent: s.sent + 1 }))
    await refresh($, `${to} için sıraya alındı.`)
  } catch (error) {
    await refresh($, String(error))
  }
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'inbox', description: 'Handoff inbox of this project' })

    return next(e)
  })

  on('command.run', { command: 'inbox' }, async $ => {
    await refresh($)
    await $.ui.open({ id: PANE, title: 'Handoff' })

    return { text: 'Handoff paneli açıldı.' }
  })

  on('ui.render', { component: 'Pane', requestId: PANE }, async ($, e) => {
    const { Box, Text, Button, Input } = $.ui.resolve(e)
    const s = await read($, inbox)
    const { isWrapped, me, project } = await session($)

    return (
      <Box flexDirection="column" gap={1}>
        <Text bold>{project.split('/').pop()}</Text>
        <Box flexDirection="column">
          <Text bold>Gelen</Text>
          {s.items.length === 0 && <Text dimColor>Bekleyen yok.</Text>}
          {s.items.map(item => (
            <Box key={item.id} flexDirection="column">
              <Text>
                {item.from}: {item.goal}
              </Text>
              <Box gap={2}>
                {isWrapped && <Button key={`take-${item.id}`} onPress={() => take($, item.id)}>Al</Button>}
                <Button key={`reject-${item.id}`} onPress={() => reject($, item.id)}>Reddet</Button>
              </Box>
            </Box>
          ))}
          {!isWrapped && <Text dimColor>Almak için oturumu `raios run` ile aç.</Text>}
        </Box>
        <Box flexDirection="column">
          <Text bold>Gönder</Text>
          <Box gap={2}>
            {s.agents.map(a => (
              <Button
                key={`to-${a}`}
                onPress={() => update($, inbox, old => ({ ...old, to: a }))}
              >
                {s.to === a ? `● ${a}` : a}
              </Button>
            ))}
          </Box>
          <Input
            key={`message-${s.sent}`}
            placeholder="Mesaj yaz, Enter ile gönder"
            submitLabel="gönder"
            rows={4}
            onSubmit={text => send($, text)}
          />
        </Box>
        <Button key="refresh" onPress={() => refresh($)}>Yenile</Button>
        {s.note !== '' && <Text dimColor>{s.note}</Text>}
      </Box>
    )
  })
}
