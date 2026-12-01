# Security policy

ferric is [experimental](README.md). It has no supported releases yet. We fix security problems on `main`.

## Report a vulnerability

Do not open a public issue, pull request or discussion for a security problem.

Report it privately with GitHub's private vulnerability reporting: open the repository's **Security** tab and click **Report a vulnerability** (or go to `https://github.com/unstoppableweb/ferric/security/advisories/new`).

<!-- If the maintainers choose an email address instead, replace the paragraph above with: "Send the report to <security contact email>." -->

Include:
- what the problem is and what an attacker can do with it;
- the steps to reproduce it, with the ferric commit, the OS and its version;
- any logs or output that show it. Remove tokens, passwords and other secrets first.

We try to answer within a few working days. We tell you when the fix is on `main`, and we credit you in the advisory unless you ask us not to.

## Scope

These are in scope:
- a way to make ferric delete, trim or overwrite data outside a target that it manages;
- a way to make ferric send a signal to a process that is not its own build's;
- a way around the recursion guard, the slot ledger or the free-space floor that another user or a sandboxed process can use.

ferric does not protect against a hostile process of the same user. See the [trust boundary](docs/pruning.md#trust-boundary). You can report a problem that requires such a process. It can be a documented limit rather than a bug.
