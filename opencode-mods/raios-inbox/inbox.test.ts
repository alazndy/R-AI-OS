import { strict as assert } from 'node:assert'
import { test } from 'node:test'

import { sendArgs, startCommand, waiting } from './inbox.ts'

const row = { id: 'h1', from_agent: 'codex_kaira', to_agent: 'opencode_kaira', delivery_status: 'pending', user_status: null, account: null, message: 'GOAL: fix it\nmore' }

test('only waiting handoffs for this agent', () => {
  assert.deepEqual(waiting([row, { ...row, user_status: 'removed' }, { ...row, to_agent: 'claude_kaira' }]), [
    { id: 'h1', from: 'codex', goal: 'fix it' },
  ])
})

test('an account goes into the send and start commands', () => {
  assert.ok(sendArgs('claude:default', '-n hi', '/p').includes('--account=default'))
  assert.ok(sendArgs('claude:default', '-n hi', '/p').includes('--msg=-n hi'))
  assert.equal(startCommand('claude:ancyra'), 'CLAUDE_CONFIG_DIR=$HOME/.claude-ancyra raios run claude')
  assert.equal(startCommand('codex'), 'raios run codex')
  assert.throws(() => startCommand('claude:a;rm'))
})
