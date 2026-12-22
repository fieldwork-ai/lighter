# lighter 0.13.12

A server on your Mac that sends its reply and closes at once no longer leaves a container waiting for an end that never comes (#116). A machine with cooperative resources keeps its page cache and the Mac's kernel memory in proportion to what it is using (#117, #119), a published port opens whichever Docker Engine is in the guest (#122), and a model on the Neural Engine no longer costs its container several times its own size (#121). Thanks to @petrfilip, who found three of these, brought the cause with each and wrote the fixes for two of them, to @ParalaXEngineering for measuring where the model's memory went, and to @skwiz0d for the log that led to the first.

## What went wrong

**A container could wait for good on a connection that had ended** (#116). The guest joins a stream's two sockets in its kernel once there is a byte to carry. A server on the Mac that wrote its reply and closed straight away could close in the moment between the guest's last look and the join, and the joined stream was never told: the container had every byte, and no end. It was 56 of 8,000 such connections on an M5. The `Not supported (os error 95)` in the same report is a connection the Mac's side had already reset. It was carried correctly and counted as a refused join, which it is not.

**With cooperative resources, page cache was only given back from the first 2 GiB** (#117). The pass that evicts cache nothing has read for an hour took its range from the memory the guest booted with, and never looked at what was plugged in later.

**With cooperative resources, the Mac kept bookkeeping for memory the guest had never had** (#119). Each 16 KiB page of a guest's memory costs macOS some kernel memory, about 24 MiB for each GiB, and all of it was set up after boot for the whole ceiling. A guest that could grow to 16 GiB cost the Mac some 400 MiB that it cannot page out, whatever the guest used.

**With Docker Engine 29 in the guest, a port published after the start was not forwarded** (#122). Engine 29 dropped a field from its events that lighter looked for. The engine lighter ships, 28.3.3, still sends it.

**A model on the Neural Engine stayed in the container's memory, several times over** (#121). A 90 MiB model held 667 MiB through the custom operator, and 309 MiB through the plugin provider, for a model that runs on the Mac.

**`lighter start` refused to run if the login agent named a release that had gone**, although starting is what puts such an agent right.

## What changed

- **The guest's kernel reads the end of a joined stream from the connection's state**, so it does not matter which came first, the end or the join. Streams that ended before their join are no longer counted as refused by `lighter doctor`, or logged.
- **The idle pass covers a cooperative machine's whole range from boot.** With the pass set to eight seconds for the test, a guest that had kept 980 MiB of cache kept 108.
- **A block of memory is backed when the guest plugs it in and let go, bookkeeping included, when it is unplugged.** At an 8 GiB ceiling the Mac's map entries go from 527,000 to about 150,000 at boot, and come back to about 175,000 after a burst. Growing again after shrinking costs about 0.2 s more for 4 GiB.
- **Ports and container names follow Docker's events without reading their fields.**
- **`lighter_ane_wrap_file`** wraps a model by its path. The container then holds none of it: the 90 MiB model above takes 36 MiB, less than ONNX Runtime's own CPU session (134). The file has to be there, unchanged, when the model first runs. Code that calls `lighter_ane_wrap` works as before and holds 307 MiB, and the plugin provider about 130. The [Frigate example](../examples/frigate-ane) uses the new call; copy its `lighter_ane.py` again to get it. See [the Neural Engine](gpu.md).

## Upgrading

On Homebrew 7, trust the tap once first:

```
brew trust fieldwork-ai/tap
brew upgrade lighter
lighter restart
```

If `brew services` starts lighter, `brew services restart lighter` instead of `lighter restart`. Or `lighter update download` then `lighter upgrade --restart` if you installed with the install script.

## Also

- The guest's kernel, agent and Neural Engine library are rebuilt; the Alpine packages are 0.13.11's. The data epoch remains **1**.
- Gate m3-streams checks servers that end at once, m6c the idle pass's range and the Mac's map entries, and m10 what wrapping a model leaves behind.
