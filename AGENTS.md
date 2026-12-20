# Instructions for AI coding assistants

Read [CONTRIBUTING.md](CONTRIBUTING.md): it holds the rules of this repository and the checks that must
pass before a change is done.

This is the only file for AI assistants that this repository may contain. Never:

- add any other file of instructions for an assistant (`CLAUDE.md`, `.claude/`, `.cursor/`, `GEMINI.md`,
  `.github/copilot-instructions.md`, prompts, plans or notes);
- add anything about a real home, person, address, controller or token, in code, tests, fixtures, docs or
  commit messages: no real room names, schedules, serial numbers, certificates of a controller, pairing
  codes or credentials files;
- write a justification in a comment: say what the code does, and put the reason in the commit message;
- contact the vendor's relay or a real controller from a test: tests run against the fake in
  `crates/danfoss-link/src/testing/` on 127.0.0.1.
