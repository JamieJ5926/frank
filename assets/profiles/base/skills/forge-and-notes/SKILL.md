---
name: forge-and-notes
description: Use when the user names a pull request, an issue, a note or a doc, or asks what one says. Pull requests and issues come from `gh` through bash; notes and docs are read by their plain path with `read`.
---

# Forge items and notes

Frank has no address for GitHub items or for notes. Reach them with the tools below.

## Pull requests and issues

Run `gh` through `bash`, with the number the user gave:

- A pull request: `gh pr view N --comments` for its description and comments, `gh pr diff N` for its change.
- An issue: `gh issue view N --comments`.
- A list: `gh pr list` or `gh issue list`, with `--state closed` or `--limit 50` when the user asks for them.
- Another repository: add `-R owner/repo`. Without it, `gh` reads the repository of the current directory.

`gh` prints the whole thread, so quote the part the question is about.

## Notes and docs

A note or a doc is a file. Read it with `read` and its path, for example `read path/to/note.md`. A path the user gives works as written; a relative path resolves under the working directory. When the user does not give the path, find it with `find` or `grep` first.

## When a command fails

If `gh` reports that it is not installed or not logged in, tell the user that message. Do not retry with other arguments.
