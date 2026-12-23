// Pi's bash has no default timeout, and `timeout N cmd` only asks politely. Pi's own
// timeout kills the whole process tree and lets the session carry on.
// ponytail: fixed limits, below the default 600s idle watchdog; pass idle_secs in if projects lower it.
const hook = (pi) => {
  pi.on('tool_call', ({ toolName, input }) => {
    if (toolName === 'bash') input.timeout = Math.min(input.timeout ?? 300, 540);
  });
};
module.exports = hook;
// Pi loads extensions through the `jiti` package, which its pinned bundle leaves out.
// This file is plain JS, so it stands in for jiti instead of mounting an unpinned one.
module.exports.createJiti = () => ({ import: async () => hook });
