# lighter 0.13.13

A container with one folder from the Mac mounted inside another no longer loses the inner one while it runs (#125). Thanks to @petrfilip, who found it, worked out the cause and wrote the test that is now in lighter's gates.

If you mount folders inside other mounted folders, this release is worth taking soon: writes to a mount that had vanished went to the folder underneath it.

## What went wrong

**A mount nested in a shared folder could vanish from a running container** (#125). When a lot changes on the Mac at once, such as a new git worktree, macOS stops saying which files changed and says only that some did. lighter then has the guest distrust every name it holds, and the guest dropped each one without asking whether it still meant the same file. Linux removes any mount at or under a name it drops. `docker inspect` went on listing the mount, the files in it seemed to be gone, and new files were written to the folder it had covered, until the container was restarted. 0.12.4 fixed the same thing for a change to a single file (#70).

## What changed

- **After losing track, the guest asks the Mac again about each name and keeps it if it is still the same file.** Its mounts stay. In a test that adds git worktrees for 20 seconds, 0.13.12 kept neither of two nested mounts and this release kept both, in every run.
- **lighter takes file changes from macOS as they arrive and looks them up on a thread of its own.** In the same test it used between a quarter and a half less of the Mac's CPU, and macOS usually lost track less often.

A mounted folder that is really deleted or replaced on the Mac still loses its mount, as before.

## If you were affected

Restart the container to get its mounts back. Files written while a mount was missing are on the Mac, in the folder the mount had covered: for `-v ~/a:/w -v ~/b:/w/b`, look in `~/a/b`.

## Upgrading

On Homebrew 7, trust the tap once first:

```
brew trust fieldwork-ai/tap
brew upgrade lighter
lighter restart
```

If `brew services` starts lighter, `brew services restart lighter` instead of `lighter restart`. Or `lighter update download` then `lighter upgrade --restart` if you installed with the install script.

## Also

- Only the guest's kernel is rebuilt; its root filesystem is 0.13.12's, unchanged. The data epoch remains **1**.
- Gate m4 checks nested mounts through a lost notification and a burst of changes on the Mac, and that a name which has come to mean another file is followed.
