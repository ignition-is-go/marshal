type ObservedTitle = { title: string; appliedPrefix?: string; pending?: string };

export class SessionTitles<Id extends string> {
  private readonly sessions = new Map<Id, ObservedTitle>();

  constructor(
    private readonly nickname: (id: Id) => string | undefined,
    private readonly update: (id: Id, title: string) => Promise<void>,
    private readonly log: (message: string) => void,
  ) {}

  observe(id: Id, title: string): void {
    const current = this.sessions.get(id) ?? { title };
    current.title = title;
    this.sessions.set(id, current);
    this.apply(id, current);
  }

  remove(id: Id): void {
    this.sessions.delete(id);
  }

  refresh(): void {
    for (const [id, current] of this.sessions) this.apply(id, current);
  }

  private apply(id: Id, current: ObservedTitle): void {
    const nickname = this.nickname(id);
    // Leave the placeholder in place so OpenCode can generate the first title.
    if (!nickname || !current.title || /^(New session|Child session) - /.test(current.title)) return;
    const prefix = `${nickname} · `;
    if (current.title.startsWith(prefix)) {
      current.appliedPrefix = prefix;
      return;
    }
    if (current.pending) return;
    const previous = current.appliedPrefix;
    const base = previous && current.title.startsWith(previous)
      ? current.title.slice(previous.length)
      : current.title;
    const title = prefix + base;
    current.pending = title;
    void this.update(id, title).then(() => {
      current.appliedPrefix = prefix;
    }).catch((error: unknown) => {
      this.log(`marshal: cannot update OpenCode session title: ${String(error)}`);
    }).finally(() => {
      current.pending = undefined;
    });
  }
}
