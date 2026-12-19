// The part with no OpenCode in it, so `node --test` can run it.

export type Row = {
  id: string
  from_agent: string
  to_agent: string
  delivery_status: string
  user_status: string | null
  account: string | null
  message: string
}

const ME = 'opencode_kaira'

export const NAMES: Record<string, string> = {
  'claude:ancyra': 'a-claude',
  'claude:default': 'p-claude',
}

export function waiting(rows: Row[]) {
  return rows
    .filter(r => r.to_agent === ME && r.delivery_status === 'pending' && !r.user_status && !r.account)
    .map(r => ({
      id: r.id,
      from: r.from_agent.replace(/_kaira$/, ''),
      goal: (r.message.split('\n')[0] ?? '').replace(/^GOAL:\s*/, '').slice(0, 120),
    }))
}

export function sendArgs(target: string, message: string, project: string) {
  const [agent, account] = target.split(':')

  return [
    'handoff',
    `--to=${agent}-kaira`,
    ...(account ? [`--account=${account}`] : []),
    '--status=success',
    `--msg=${message}`,
    `--project=${project}`,
  ]
}

// Typed into a shell. `$HOME` stays literal: the tmux tab color rule matches the prefix.
export function startCommand(target: string) {
  const [agent, account] = target.split(':')
  if (account === undefined) return `raios run ${agent === 'antigravity' ? 'agy' : agent}`
  if (!/^[A-Za-z0-9_-]+$/.test(account)) throw new Error(`bad account name: ${account}`)

  return `CLAUDE_CONFIG_DIR=$HOME/${account === 'default' ? '.claude' : `.claude-${account}`} raios run claude`
}
