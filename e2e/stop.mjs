// A run cut off by Ctrl-C or a kill stops the `davy serve` it started,
// so no server outlives it and holds its port and data directory.

/** Kills each child `children()` gives that still runs when the run gets
 * SIGINT or SIGTERM, then exits as that signal would have. */
export function stopOnSignal(children) {
  for (const [signal, code] of [['SIGINT', 130], ['SIGTERM', 143]]) {
    process.once(signal, () => {
      for (const child of children()) if (child && child.exitCode === null) child.kill()
      process.exit(code)
    })
  }
}
