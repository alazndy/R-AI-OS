import { Plugin } from '@opencode/plugin/tui'
import { execFile } from 'node:child_process'
import { existsSync, readdirSync } from 'node:fs'
import { homedir } from 'node:os'
import { delimiter, join } from 'node:path'

import { NAMES, type Row, sendArgs, startCommand, waiting } from './inbox.ts'

function run(command: string, args: string[]) {
  return new Promise<string>((resolve, reject) => {
    const env = { ...process.env, RAIOS_AGENT_IDENTITY: 'opencode_kaira' }
    execFile(command, args, { env, timeout: 30_000 }, (error, stdout, stderr) =>
      error ? reject(new Error(stderr.trim().slice(0, 200) || error.message)) : resolve(stdout.trim()),
    )
  })
}

const project = () => process.env.RAIOS_WRAPPER_PROJECT_PATH ?? process.cwd()

const installed = (bin: string) => (process.env.PATH ?? '').split(delimiter).some(dir => existsSync(join(dir, bin)))

// Each Claude account by its config directory, then the other installed agents.
function targets() {
  const claude = readdirSync(homedir())
    .filter(name => name.startsWith('.claude') && existsSync(join(homedir(), name, 'settings.json')))
    .map(name => `claude:${name.slice('.claude'.length).replace(/^-+/, '') || 'default'}`)
    .sort()

  return [...claude, ...[['codex', 'codex'], ['agy', 'antigravity']].filter(([bin]) => installed(bin!)).map(([, name]) => name!)]
}

const list = async () =>
  waiting(JSON.parse(await run('raios', ['--json', 'handoffs', 'list', '--project', project()])) as Row[])

export default Plugin.define({
  id: 'raios.inbox',
  setup(context) {
    const say = (message: string, variant: 'info' | 'success' | 'error' = 'info') =>
      context.ui.toast.show({ title: 'Handoff', message, variant })

    const answer = async (id: string) => {
      const choice = await context.ui.dialog.select({
        title: 'Handoff',
        options: [
          { title: '✔ Al', value: 'take' },
          { title: '✖ Reddet', value: 'remove' },
          { title: 'Beklet', value: 'leave' },
        ],
      })
      if (choice === 'remove') {
        await run('raios', ['handoffs', 'remove', id])
        say('Reddedildi.', 'success')
      }
      if (choice !== 'take') return
      // Checked first: taking marks it delivered, so the text must have somewhere to go.
      const route = context.ui.router.current()
      if (route.type !== 'session') return say('Önce bir oturum aç, sonra al.', 'error')
      const text = await run('raios', ['handoffs', 'take', id])
      await context.client.session.prompt({
        sessionID: route.sessionID,
        text: `The user accepted this handoff in /inbox. Work on it.\n\n${text}`,
      })
    }

    const open = async (target: string) => {
      const here = process.env.TMUX_PANE
      const pane = await run('tmux', ['split-window', '-h', ...(here ? ['-t', here] : []), '-c', project(), '-P', '-F', '#{pane_id}'])
      await run('tmux', ['send-keys', '-t', pane, '-l', startCommand(target)])
      await run('tmux', ['send-keys', '-t', pane, 'Enter'])
    }

    const send = async (target: string, thenOpen: boolean) => {
      const message = await context.ui.dialog.prompt({ title: `${NAMES[target] ?? target} için mesaj` })
      if (!message?.trim()) return
      await run('raios', sendArgs(target, message, project()))
      say('Sıraya alındı.', 'success')
      if (thenOpen) await open(target)
    }

    const inbox = async () => {
      const items = await list()
      const choice = await context.ui.dialog.select({
        title: `Handoff — ${project().split('/').pop()}`,
        options: [
          ...items.map(i => ({ title: `▸ ${i.from}: ${i.goal}`, value: `item ${i.id}`, category: 'Gelen' })),
          ...targets().flatMap(t => {
            const name = NAMES[t] ?? t

            return [
              { title: name, value: `send ${t}`, category: 'Gönder' },
              { title: name, value: `both ${t}`, category: 'Gönder ve aç' },
              { title: name, value: `open ${t}`, category: 'Aç' },
            ]
          }),
        ],
      })
      if (!choice) return
      const [kind, value] = choice.split(' ') as [string, string]
      if (kind === 'item') await answer(value)
      else if (kind === 'open') await open(value)
      else await send(value, kind === 'both')
    }

    context.keymap.layer(() => ({
      mode: 'global',
      commands: [
        {
          id: 'raios.inbox',
          title: 'Handoff inbox',
          palette: true,
          slash: { name: 'inbox' },
          run: async () => {
            await inbox().catch(error => say(String(error), 'error'))
          },
        },
      ],
    }))

    // No prompt hook here, so look now and then and announce each handoff once.
    const seen = new Set<string>()
    const look = async () => {
      for (const item of await list()) {
        if (seen.has(item.id)) continue
        seen.add(item.id)
        say(`${item.from}: ${item.goal} — /inbox`)
      }
    }
    const tick = () => void look().catch(() => undefined)
    tick()
    const timer = setInterval(tick, 30_000)

    return () => clearInterval(timer)
  },
})
