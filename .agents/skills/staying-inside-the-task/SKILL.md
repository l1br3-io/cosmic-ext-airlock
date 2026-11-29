---
name: staying-inside-the-task
description: Airlock's owner ruling (2026-11-29) on what a task's text asks for, and that alone — its gates, its scope, and a question wherever a real decision is left open. Use when implementing a task from a tasks/<module-id>.md chunk, inside or outside /build, from its start through any check beyond the task's gates, fix beside the task, or choice its text leaves open.
---

# Staying inside the task

Owner ruling, 2026-11-29.

A task is done by what its text asks, and by that alone: its gates,
its scope, and a question wherever a real decision is left open.

- **The gate list closes at `just check`.** A task's own pins, each
  seen red first, then `just check`. The serialized legs
  (`just test -- --test-threads=1`) run at a chunk's checkpoints,
  where the chunk names them.
- **Proof is the red test.** The Definition of Done's line is the
  whole of it: a test that fails without the change and passes with
  it. Any check beyond the gate list, mutation testing included, is
  the owner's to ask for, by name.
- **One green run is the record.** A gate that passed stands until an
  edit changes what it reads.
- **A real decision is a question.** A choice the task's text leaves
  open, when it is hard to undo or the owner would clearly want a say
  in it, stops the work for an answer, in a watched session and in an
  unattended run alike (`build.md`, the autonomous run's step 6).
  Everyday choices are the agent's own, written down for the list at
  the end. Where the task's text looks wrong, follow it and write the
  doubt on that list.
- **A finding beside the task goes on that list.** A bug, a missing
  pin, a stale doc, a clumsy name: written down and left alone. When
  the task cannot be finished without fixing it, that is a question.
- **Edit source directly.** A throwaway script suits one job, the
  same mechanical change over many sites (or reading the reach of a
  large deletion), and is written once against the text as it
  stands. After its second miss, the edits go straight into the file.
- **Name anything beyond the normal checks as it starts.** One line:
  what it is, and that the owner can stop it.
- **Report as you go, and list the rest at the end.** One line per
  task once it is committed: what is done, the commit, what is next.
  When the work ends, one list of every written-down choice, doubt,
  and finding, grouped by task with its commit.
