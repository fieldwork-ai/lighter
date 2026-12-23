#!/usr/bin/env python3
"""Prove notification-loss recovery and independent cache expiry.

The benchmark VMM creates and mutates fixtures in its own process, so FSEvents
IgnoreSelf suppresses their individual notifications. Control files stay outside
the watched share. The probe disables the hot-directory cache cooldown so
setup events cannot give its initial lookups zero validity. A control phase
proves one second of stale data before a reset or overflow is injected.
The expiry case withholds notifications and checks ordinary names and changed
file attributes; existing mmaps and same-size/same-mtime data still require an
invalidation. Reset cases force long leases so expiry cannot mask a lost reset.

The `nested` case asks whether bind mounts nested in a share survive in running
containers (issue #125), and reads the answer from their /proc/self/mountinfo:
after an ordinary notification, after an injected reset, and through a burst of
file changes on the Mac such as a checkout makes. Every mount source lives
under one top directory of the share, as a user's directories do under /Users,
so a single lookup from the share root can reach all of them.
The guest memory policy is off: when the host is short of memory it evicts the
guest's caches, which looks like an invalidation nobody sent.
"""
import argparse
import hashlib
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import tempfile
import time

GUEST = r'''
import mmap, os, resource, signal, sys, time
from pathlib import Path
p = Path('/work')
expiry = sys.argv[1] == 'expiry'
ef = open(p/'empty', 'rb', buffering=0)
f = open(p/'content', 'rb', buffering=0)
mf = open(p/'mapped', 'rb', buffering=0)
mm = mmap.mmap(mf.fileno(), 0, access=mmap.ACCESS_READ)
tf = open(p/'truncated', 'rb', buffering=0)
tm = mmap.mmap(tf.fileno(), 0, access=mmap.ACCESS_READ)
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
old_mtime = (p/'content').stat().st_mtime_ns

def check(new):
    if not expiry:
        f.seek(0)
        assert f.read() == (b'after!!' if new else b'before!'), 'open descriptor'
        assert (p/'content').read_bytes() == (b'after!!' if new else b'before!'), 'path contents'
        assert mm[:] == (b'mappedB' if new else b'mappedA'), 'existing mmap'
    ef.seek(0)
    assert ef.read() == (b'filled' if new else b''), 'open descriptor attributes'
    assert (p/'empty').read_bytes() == (b'filled' if new else b''), 'empty-file attributes'
    assert (p/'missing').exists() == new, 'negative dentry'
    assert (p/'gone').exists() != new, 'deleted dentry'
    assert (p/'renamed').exists() != new, 'rename source'
    assert (p/'renamed-new').exists() == new, 'rename destination'
    if not expiry or not new:
        assert (p/'replaced').read_bytes() == (b'second' if new else b'first'), 'replaced file'
    assert sorted(os.listdir(p/'dir')) == (['new'] if new else []), 'directory listing'
    assert (p/'content').stat().st_mtime_ns == old_mtime, 'same-mtime fixture'
    if not new:
        assert tm[0] == ord('x'), 'mapped truncation precondition'

def check_truncated_mapping():
    child = os.fork()
    if child == 0:
        value = tm[0]
        os._exit(1)
    _, status = os.waitpid(child, 0)
    assert os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGBUS, 'host-truncated mmap must SIGBUS'

check(False)
print('READY', flush=True)
for command in sys.stdin:
    command = command.strip()
    try:
        if command == 'old':
            end = time.monotonic() + 1
            while time.monotonic() < end:
                check(False)
                time.sleep(.01)
        elif command == 'new':
            end = time.monotonic() + (22 if expiry else 5)
            while True:
                try:
                    check(True)
                    if not expiry:
                        check_truncated_mapping()
                    break
                except (AssertionError, FileNotFoundError):
                    if time.monotonic() >= end:
                        raise
                    time.sleep(.01)
        else:
            raise AssertionError('unknown command')
        print('PASS ' + command, flush=True)
    except Exception as exc:
        print('FAIL ' + command + ': ' + str(exc), flush=True)
        sys.exit(1)
'''


def run(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=kwargs.pop('timeout', 60), **kwargs)


def line(proc, timeout=15):
    if not select.select([proc.stdout], [], [], timeout)[0]:
        raise RuntimeError('guest probe did not answer')
    answer = proc.stdout.readline().strip()
    if not answer:
        raise RuntimeError('guest probe exited before answering')
    return answer


def wait_for(predicate, limit=60):
    deadline = time.monotonic() + limit
    while not predicate():
        if time.monotonic() >= deadline:
            raise RuntimeError('probe timed out')
        time.sleep(.02)


# The nested case. `used` walks its mounts, `idle` never does, and `control`
# has its mount point on the container's own filesystem.
NESTED = ['/w/x/repo', '/w/x/repo/var']
MOUNTS = {'used': ['/w'] + NESTED, 'idle': ['/w'] + NESTED, 'control': ['/repo']}
RESET_LOG = 'filesystem event detail lost'


def nested_fixtures(share):
    for name in ('used', 'idle'):
        tree = share/'home'/name
        (tree/'sess/x/repo').mkdir(parents=True)
        (tree/'repo/var').mkdir(parents=True)
        (tree/'var').mkdir()
        (tree/'repo/hello.txt').write_text('hello')
    (share/'home/control/repo').mkdir(parents=True)
    (share/'home/control/repo/hello.txt').write_text('hello')
    (share/'home/unrelated').mkdir()


def nested_probe(docker, share, host, boot_log):
    def inside(name, script, check=True):
        return subprocess.run(docker + ['exec', name, 'sh', '-c', script], check=check,
                              timeout=30, capture_output=True, text=True).stdout

    def start(name, *volumes):
        options = [part for volume in volumes for part in ('-v', volume)]
        run(*docker, 'run', '-d', '--name', name, *options, 'python:3.13-alpine',
            'sleep', '600', stdout=subprocess.DEVNULL)

    def missing(name):
        """The expected mount points that the container no longer has."""
        table = inside(name, 'cat /proc/self/mountinfo')
        present = {entry.split()[4] for entry in table.splitlines()}
        return [point for point in MOUNTS[name] if point not in present]

    def state(label):
        lost = {name: missing(name) for name in MOUNTS}
        summary = ', '.join(f'{name} lost {" ".join(points)}' if points else f'{name} intact'
                            for name, points in lost.items())
        print(f'nested: {label}: {summary}', flush=True)
        return lost

    def resets():
        return boot_log.read_text(errors='replace').count(RESET_LOG)

    def walk():
        # Exit status ignored: whether the mounts are still there is read
        # from mountinfo.
        inside('used', 'ls /w/x/repo /w/x/repo/var', check=False)

    def walk_for(seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            walk()
            time.sleep(.2)

    for name in ('used', 'idle'):
        tree = f'/mnt/probe/home/{name}'
        start(name, f'{tree}/sess:/w', f'{tree}/repo:/w/x/repo:ro', f'{tree}/var:/w/x/repo/var')
    start('control', '/mnt/probe/home/control/repo:/repo:ro')
    # Mounts the share root, to look names up from there. Its own probes stay
    # outside `home` until the last step.
    start('observer', '/mnt/probe:/share')
    print('nested: guest ' + inside('observer', 'uname -rv').strip(), flush=True)
    for name in MOUNTS:
        assert not missing(name), f'inconclusive: {name} started without {missing(name)}'

    walk_for(5)
    quiet = state('5s without a reset')

    # An ordinary notification: another process on the Mac touches and tags the
    # directories the mounts sit in. The guest has cached that `arrived` does
    # not exist, so seeing it proves the notifications were delivered.
    inside('used', 'test ! -e /w/x/arrived')
    sess = share/'home/used/sess'
    for path in (sess/'x', sess/'x/repo'):
        os.utime(path)
        run('xattr', '-w', 'sh.lighter.probe', '1', str(path))
    (sess/'x/arrived').write_text('')
    wait_for(lambda: inside('used', 'test -e /w/x/arrived && echo yes || true').strip() == 'yes', 15)
    walk_for(2)
    notified = state('after an ordinary notification and a lookup')

    # `missing` is written by the VMM, which FSEvents does not report, over a
    # cached negative entry: seeing it proves the guest handled the reset.
    inside('observer', 'test ! -e /share/missing')
    host('mutate')
    inside('observer', 'test ! -e /share/missing')
    assert not resets(), 'inconclusive: the host lost filesystem events by itself'
    host('reset')
    wait_for(lambda: inside('observer', 'test -e /share/missing && echo yes || true').strip() == 'yes', 15)
    time.sleep(2)
    unvisited = state('after a reset, before any lookup of the mounts')
    walk()
    visited = state('after `used` looked its own paths up')
    inside('observer', 'stat /share/home/unrelated')
    rooted = state('after a lookup of an unrelated name from the share root')
    control_reads = inside('control', 'cat /repo/hello.txt', check=False) == 'hello'
    assert resets() == 1, 'inconclusive: the host lost filesystem events by itself'

    # What checkouts do: enough changes at once that a listener which is slow
    # to take them loses detail. The log counts resets at powers of two.
    seed = share.parent/'seed'
    for directory in range(40):
        (seed/str(directory)).mkdir(parents=True)
        for name in range(50):
            (seed/str(directory)/str(name)).write_text('x')
    work = share/'home/unrelated'
    churn = [subprocess.Popen(['sh', '-c', 'while :; do cp -R "$1" "$2" && rm -rf "$2"; done',
                               'churn', str(seed), str(work/str(writer))], start_new_session=True)
             for writer in range(6)]
    try:
        walk_for(12)
        inside('observer', 'stat /share/home/unrelated')
    finally:
        for writer in churn:
            os.killpg(writer.pid, signal.SIGKILL)
            writer.wait()
    counted = [int(n) for n in re.findall(r'resets\S*?=\S*?(\d+)', re.sub(
        r'\x1b\[[0-9;]*m', '', boot_log.read_text(errors='replace')))]
    print(f'nested: 12s of six copies of 2,000 files on the Mac, {max(counted) - 1} or more resets', flush=True)
    churned = state('after them')
    control_reads = control_reads and inside('control', 'cat /repo/hello.txt', check=False) == 'hello'

    gone = []
    for snapshot in (quiet, notified, unvisited, visited, rooted, churned):
        for name, points in snapshot.items():
            gone += [f'{name}:{point}' for point in points if f'{name}:{point}' not in gone]
    assert not gone, 'mounts lost from running containers: ' + ', '.join(gone)
    assert control_reads, 'the control mount no longer reads'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin', default='target/release/examples/lighter-bench')
    parser.add_argument('--kernel', default='guest/out/Image')
    parser.add_argument('--rootfs', default='guest/out/rootfs.ext4')
    parser.add_argument('--log-dir', default='.logs/fs-reset')
    parser.add_argument('--modes', nargs='+', choices=['reset', 'overflow', 'expiry', 'nested'],
                        default=['reset', 'overflow', 'expiry', 'nested'])
    args = parser.parse_args()
    logs = Path(args.log_dir).resolve()
    logs.mkdir(parents=True, exist_ok=True)
    for mode in args.modes:
        # Under HOME: the host share and all data belong to this probe.
        with tempfile.TemporaryDirectory(prefix='lighter-reset-', dir=Path.home()) as tmp:
            root = Path(tmp)
            share = root/'share'
            share.mkdir()
            run('cp', '-c', args.rootfs, str(root/'rootfs.ext4'))
            env = dict(os.environ, LIGHTER_TEST_FS_RESET=str(root),
                       LIGHTER_FS_COOLDOWN_MS="0")
            if mode != "expiry":
                for variable in ("ATTR", "ENTRY", "DIR_ENTRY", "NEGATIVE"):
                    env[f"LIGHTER_FS_{variable}_MS"] = "300000"
            if mode == "nested":
                env["LIGHTER_MEMORY_STEER"] = "0"
                nested_fixtures(share)
                for label, path in (('kernel', args.kernel), ('rootfs', args.rootfs)):
                    with open(path, 'rb') as file:
                        digest = hashlib.file_digest(file, 'sha256').hexdigest()
                    print(f'nested: {label} sha256 {digest}', flush=True)
            socket = root/'docker.sock'
            docker = ['docker', '-H', f'unix://{socket}']
            command = [args.bin, '--kernel', args.kernel, '--disk', str(root/'rootfs.ext4'),
                       '--disk', str(root/'data.img'), '--disk-size-gib', '32', '--net',
                       '--run-dir', str(root), '--vsock', f'{socket}:2375',
                       '--share', f'probe:{share}', '--no-tty', '--cpus', '4',
                       '--memory-mib', '2048', '--cmdline',
                       f'console=ttyAMA0 panic=-1 root=/dev/vda rw init=/sbin/lighter-init '
                       f'lighter.time={int(time.time())} lighter.share=probe:/mnt/probe']
            guest = None
            with (logs/f'{mode}-boot.log').open('w') as boot:
                vm = subprocess.Popen(command, env=env, stdout=boot, stderr=subprocess.STDOUT)
                try:
                    def ready():
                        if vm.poll() is not None:
                            raise RuntimeError('VMM exited during probe boot')
                        return socket.exists() and 'AGENT listening' in (logs/f'{mode}-boot.log').read_text(errors='replace')
                    wait_for(ready)
                    with (logs/f'{mode}-pull.log').open('w') as pull:
                        run(*docker, 'pull', 'python:3.13-alpine', stdout=pull, stderr=subprocess.STDOUT, timeout=180)
                    def host(action):
                        (root/'command').write_text(action)
                        def acknowledged():
                            answer = (root/'ack').read_text() if (root/'ack').exists() else ''
                            if answer.startswith('ERROR'):
                                raise RuntimeError(answer)
                            return answer == action
                        wait_for(acknowledged, 30)
                    host('prepare')
                    if mode == 'nested':
                        nested_probe(docker, share, host, logs/f'{mode}-boot.log')
                        (root/'command').write_text('stop')
                        continue
                    with (logs/f'{mode}-guest.err').open('w') as err:
                        guest = subprocess.Popen(docker + ['run', '--rm', '-i', '-v',
                            '/mnt/probe:/work', 'python:3.13-alpine', 'python', '-u', '-c', GUEST, mode],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err, text=True)
                        assert line(guest) == 'READY', 'guest did not cache the fixtures'
                        def check(action):
                            guest.stdin.write(action+'\n')
                            guest.stdin.flush()
                            answer = line(guest, timeout=25 if mode == "expiry" and action == "new" else 15)
                            print(f'{mode}: {answer}', flush=True)
                            assert answer == 'PASS '+action, answer
                        changed_at = time.monotonic()
                        host('mutate-quiet' if mode == 'expiry' else 'mutate')
                        check('old')
                        if mode != "expiry":
                            host(mode)
                        check('new')
                        if mode == 'expiry':
                            host('assert-quiet')
                            print(f'expiry: fresh after {time.monotonic() - changed_at:.3f}s without invalidation', flush=True)
                        guest.stdin.close()
                        assert guest.wait(timeout=15) == 0
                        (root/'command').write_text('stop')
                finally:
                    if guest is not None and guest.poll() is None:
                        guest.kill()
                        guest.wait(timeout=10)
                    if vm.poll() is None:
                        vm.kill()
                    vm.wait(timeout=10)
    print('filesystem cache reset and expiry probes passed', flush=True)


if __name__ == '__main__':
    main()
