import { atom, read, update } from 'claude-code'
import type { EngineInterface, Register } from 'claude-code'

import type { Inbox, Item } from '../types'

// Binary name to handoff name. Claude is listed per account instead.
const AGENTS = { codex: 'codex', opencode: 'opencode', agy: 'antigravity' }
const inbox = atom(
  { plugin: 'raios-inbox', key: 'inbox' } as const,
  { isOpen: true, mine: [], items: [], to: 'codex', agents: [], note: '', sent: 0 } as Inbox,
  { shape: 'inbox-5' },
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

// Our two accounts by the names we type and their tmux tab colors; any other shows as `claude:<name>`.
// Plain symbols: they need no icon font.
const LOOKS: Record<string, { icon: string; name: string; color?: `#${string}` }> = {
  'claude:ancyra': { icon: '■', name: 'a-claude', color: '#cb778a' },
  'claude:default': { icon: '■', name: 'p-claude', color: '#ff9a00' },
  codex: { icon: '◆', name: 'codex' },
  opencode: { icon: '◇', name: 'opencode' },
  antigravity: { icon: '▲', name: 'agy' },
}
const look = (target: string) => LOOKS[target] ?? { icon: '□', name: target, color: undefined }

// Every Claude account, its own last: that one reaches another session of it.
// The other agents leave the sender out.
async function targets($: EngineInterface, me: string, account: string | undefined) {
  const claude = (await claudeAccounts($))
    .sort((a, b) => Number(a === account) - Number(b === account))
    .map(a => `claude:${a}`)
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
  const { mine } = await read($, inbox)
  try {
    const { me, account, project } = await session($)
    agents = await targets($, me, account)
    const rows: Row[] = JSON.parse(await raios($, ['--json', 'handoffs', 'list', '--project', project]))
    items = rows
      // "approved" with a user_status is closed; without one the list cannot tell
      // delivered from owner-approved, so only queued rows are shown.
      .filter(r => r.to_agent === me && r.delivery_status === 'pending' && !r.user_status)
      .filter(r => (!r.account || r.account === account) && !mine.includes(r.id))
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

// What the field holds, for the button beside it. No drawing reads it, so no state.
let draft = ''

/** Resolves true once the handoff is queued. */
async function send($: EngineInterface, message: string) {
  if (message.trim() === '') return false
  try {
    const { me, project } = await session($)
    const { to } = await read($, inbox)
    const [agent, toAccount] = to.split(':')
    const account = toAccount ? [`--account=${toAccount}`] : []
    const sent = await raios($, ['--json', 'handoff', `--to=${agent}-kaira`, ...account, '--status=success', `--msg=${message}`, `--project=${project}`], {
      RAIOS_AGENT_IDENTITY: me,
    })
    const { approval_id } = JSON.parse(sent) as { approval_id: string }
    await update($, inbox, s => ({ ...s, sent: s.sent + 1, mine: [...s.mine, approval_id] }))
    draft = ''
    await refresh($, `✔ ${look(to).name} için sıraya alındı.`)

    return true
  } catch (error) {
    await refresh($, String(error))

    return false
  }
}

// Queued first, so the new session finds it at start.
async function sendAndOpen($: EngineInterface) {
  if (draft.trim() === '') return refresh($, 'Önce mesaj yaz.')
  if (await send($, draft)) await open($)
}

// What to type in a shell to start a target. `$HOME` stays literal: the shell expands it,
// and the tmux tab color rule matches on the `CLAUDE_CONFIG_DIR=…` prefix.
function startCommand(target: string) {
  const [agent, account] = target.split(':')
  if (account === undefined) return `raios run ${agent === 'antigravity' ? 'agy' : agent}`
  // The name comes from a directory name and is typed into a shell.
  if (!/^[A-Za-z0-9_-]+$/.test(account)) throw new Error(`bad account name: ${account}`)
  const dir = account === 'default' ? '.claude' : `.claude-${account}`

  return `CLAUDE_CONFIG_DIR=$HOME/${dir} raios run claude`
}

async function tmux($: EngineInterface, args: string[]) {
  const ran = await $.process.run(['tmux', ...args])
  if (ran.exitCode !== 0) throw new Error(ran.stderr.trim().slice(0, 200) || 'tmux failed')

  return ran.stdout.trim()
}

// A shell pane beside this one, so it stays open after the agent exits.
async function open($: EngineInterface) {
  try {
    const { project } = await session($)
    const { to } = await read($, inbox)
    const command = startCommand(to)
    // A background session has no TMUX_PANE: tmux then splits the pane last in use.
    const here = await $.env.get('TMUX_PANE')
    const target = here ? ['-t', here] : []
    const pane = await tmux($, ['split-window', '-h', ...target, '-c', project, '-P', '-F', '#{pane_id}'])
    await tmux($, ['send-keys', '-t', pane, '-l', command])
    await tmux($, ['send-keys', '-t', pane, 'Enter'])
    await refresh($, `${look(to).name} yan panelde açılıyor.`)
  } catch (error) {
    await refresh($, String(error))
  }
}

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    await $.command.register({ name: 'inbox', description: 'Handoff inbox of this project' })
    // Open from the start, so it needs its list now.
    await refresh($)

    return next(e)
  })

  on('command.run', { command: 'inbox' }, async $ => {
    const { isOpen } = await read($, inbox)
    if (!isOpen) await refresh($)
    await update($, inbox, s => ({ ...s, isOpen: !isOpen }))

    return { text: isOpen ? 'Handoff şeridi kapandı.' : 'Handoff şeridi açıldı.' }
  })

  on('ui.render', { component: 'AbovePrompt' }, async ($, e, next) => {
    const s = await read($, inbox)
    if (!s.isOpen || e.props.hasSurvey) return next(e)
    const { Box, Text, Button, Input } = $.ui.resolve(e)
    const { isWrapped } = await session($)
    const short = (name: string) => name.replace(/_kaira$/, '')

    return (
      <Box flexDirection="column">
        <Box gap={1} flexWrap="wrap">
          <Text bold color="suggestion">✉</Text>
          {s.agents.map(a => (
            <Button key={`to-${a}`} plain onPress={() => update($, inbox, old => ({ ...old, to: a }))}>
              <Text color={look(a).color}>{look(a).icon} </Text>
              <Text color={s.to === a ? 'success' : 'inactive'} bold={s.to === a} underline={s.to === a}>
                {look(a).name}
              </Text>
            </Button>
          ))}
          <Box flexGrow={1} />
          {s.note !== '' && <Text dimColor>{s.note}</Text>}
          {s.items.length > 0 && <Text color="warning">● {s.items.length}</Text>}
          {s.to !== '' && (
            <Button key="open" plain onPress={() => open($)}>⊞ aç</Button>
          )}
          {s.to !== '' && (
            <Button key="send-open" plain onPress={() => sendAndOpen($)}>➤ gönder ve aç</Button>
          )}
          <Button key="refresh" plain onPress={() => refresh($)}>↻</Button>
          <Button key="close" plain onPress={() => update($, inbox, old => ({ ...old, isOpen: false }))}>✕</Button>
        </Box>
        {s.items.map(item => (
          <Box key={item.id} gap={1}>
            <Text color="warning">▸ {short(item.from)}</Text>
            <Text wrap="truncate-end">{item.goal}</Text>
            <Box flexGrow={1} />
            {isWrapped && (
              <Button key={`take-${item.id}`} variant="primary" onPress={() => take($, item.id)}>✔</Button>
            )}
            <Button key={`reject-${item.id}`} onPress={() => reject($, item.id)}>✖</Button>
          </Box>
        ))}
        <Input
          key={`message-${s.sent}`}
          placeholder={`✎ ${look(s.to).name} için mesaj, Enter ile gönder`}
          submitLabel="gönder"
          onInput={text => {
            draft = text
          }}
          onSubmit={async text => {
            await send($, text)
          }}
        />
      </Box>
    )
  })
}
