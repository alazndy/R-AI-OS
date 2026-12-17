export type Item = { id: string; from: string; goal: string }

export type Inbox = {
  isOpen: boolean
  /** Handoffs this session sent; never offered back to it. */
  mine: string[]
  items: Item[]
  to: string
  /** Installed agents this session can send to. */
  agents: string[]
  note: string
  /** Sent messages so far; a new value empties the field. */
  sent: number
}

declare module 'claude-code' {
  interface PluginState {
    'raios-inbox': { inbox: Shaped<Inbox> }
  }
}
