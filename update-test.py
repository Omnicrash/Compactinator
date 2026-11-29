#!/usr/bin/env python3
"""Tests updating end to end without publishing anything: ./update-test.py windows|mac [--scheduled]

Builds an old and a new test version (feature `update-test`) that trust a throwaway key and look for
updates on this computer only, then has the old one update itself. Run `windows` from WSL and `mac`
on a Mac. `--scheduled` (as root, only on a Mac that can be thrown away, like GitHub's) tests the
scheduled copy: it uses the real folders.
"""
import http.server, json, os, shutil, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
MODE = sys.argv[1]
SCHEDULED = '--scheduled' in sys.argv
OLD, NEW = '0.1.9', '0.2.9'
ASSET = {'windows': 'Compactinator.exe', 'mac': 'Compactinator-mac.zip'}[MODE]
# Windows can't reach WSL's 127.0.0.1: there it's WSL's own address, which only this PC can reach.
HOST = subprocess.run(['hostname', '-I'], capture_output=True, text=True).stdout.split()[0] if MODE == 'windows' else '127.0.0.1'
URL = f'http://{HOST}:8765/'
INSTALLED = '/Library/Application Support/Compactinator'


def run(*args, **kw):
    return subprocess.run(args, check=True, **kw)


def make_key(path):
    run('openssl', 'genpkey', '-algorithm', 'ed25519', '-out', path)
    der = run('openssl', 'pkey', '-in', path, '-pubout', '-outform', 'DER', capture_output=True).stdout
    return der[-32:].hex()


def build(version, public, out):
    env = dict(os.environ, COMPACTINATOR_TEST_KEY=public, COMPACTINATOR_TEST_VERSION=version,
               COMPACTINATOR_TEST_URL=URL + 'latest')
    target = os.path.join(HERE, 'target', 'update-test')
    cargo = ['build', '--release', '--features', 'update-test', '--target-dir']
    if MODE == 'windows':
        # WSLENV carries these over to Windows.
        env['WSLENV'] = env.get('WSLENV', '') + ':COMPACTINATOR_TEST_KEY:COMPACTINATOR_TEST_VERSION:COMPACTINATOR_TEST_URL'
        script = ("$env:PATH = \"$env:USERPROFILE\\.cargo\\bin;$env:PATH\"; "
                  "cargo build --release --features update-test --target-dir target\\update-test; exit $LASTEXITCODE")
        run('powershell.exe', '-NoProfile', '-Command', script, cwd=HERE, env=env, stdin=subprocess.DEVNULL)
        shutil.copy(os.path.join(target, 'release', 'compactinator.exe'), out)
    else:
        run('cargo', *cargo, target, cwd=HERE, env=env)
        shutil.copy(os.path.join(target, 'release', 'compactinator'), out)


def bundle(program, version, folder):
    """A bundle like macos/bundle.sh makes, with a bundle id of its own."""
    app = os.path.join(folder, 'Compactinator.app')
    os.makedirs(app + '/Contents/MacOS')
    shutil.copy(program, app + '/Contents/MacOS/compactinator')
    plist = open(os.path.join(HERE, 'macos/Info.plist')).read().replace('@VERSION@', version)
    plist = plist.replace('net.omnicrash.compactinator', 'net.omnicrash.compactinator.updatetest')
    open(app + '/Contents/Info.plist', 'w').write(plist)
    run('codesign', '--force', '--deep', '--sign', '-', app, stderr=subprocess.DEVNULL)
    return app


class Server(http.server.BaseHTTPRequestHandler):
    files = {}

    def do_GET(self):
        body = self.files.get(self.path)
        self.send_response(200 if body is not None else 404)
        self.send_header('Content-Length', str(len(body or b'')))
        self.end_headers()
        self.wfile.write(body or b'')

    def log_message(self, *args):
        pass


def serve(version, data, sig):
    assets = [{'name': ASSET, 'browser_download_url': URL + 'asset'}]
    if sig is not None:
        assets.append({'name': ASSET + '.sig', 'browser_download_url': URL + 'sig'})
    Server.files = {'/latest': json.dumps({'tag_name': 'v' + version, 'assets': assets}).encode(), '/asset': data}
    if sig is not None:
        Server.files['/sig'] = sig


def sign(key, version, data, work):
    path = os.path.join(tempfile.mkdtemp(dir=work), ASSET)
    open(path, 'wb').write(data)
    run('bash', os.path.join(HERE, 'sign.sh'), key, version, path)
    return open(path + '.sig', 'rb').read()


def main():
    # On the dev drive for Windows: it can't run a program from inside WSL.
    work = tempfile.mkdtemp(prefix='compactinator-update-', dir='/mnt/d/tmp' if MODE == 'windows' else None)
    work = os.path.realpath(work)
    try:
        return test(work)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def test(work):
    key, other = os.path.join(work, 'key.pem'), os.path.join(work, 'other.pem')
    public = make_key(key)
    make_key(other)
    old, new = os.path.join(work, 'old'), os.path.join(work, 'new')
    build(OLD, public, old)
    build(NEW, public, new)

    def packed(program, version):
        if MODE == 'windows':
            return open(program, 'rb').read()
        folder = tempfile.mkdtemp(dir=work)
        out = os.path.join(folder, ASSET)
        run('ditto', '-c', '-k', '--keepParent', bundle(program, version, folder), out)
        return open(out, 'rb').read()

    good, older = packed(new, NEW), packed(old, OLD)
    changed = bytearray(good)
    changed[len(changed) // 2] ^= 1
    sig = sign(key, NEW, good, work)
    # name, offered version, download, signature, whether it may be installed, expected in the log
    cases = [
        ('a good update', NEW, good, sig, True, f'found {NEW}'),
        ('a changed download', NEW, bytes(changed), sig, False, 'refused'),
        ("someone else's key", NEW, good, sign(other, NEW, good, work), False, 'refused'),
        ('an old version offered as a newer one', '9.9.9', older, sign(key, OLD, older, work), False, 'refused'),
        ('a good download offered as another version', '9.9.9', good, sig, False, 'refused'),
        ('a cut-off signature', NEW, good, sig[:-1], False, 'refused'),
        ('a missing signature', NEW, good, None, False, 'nothing newer'),
        ('the same version', OLD, older, sign(key, OLD, older, work), False, 'nothing newer'),
        ('an odd version name', NEW + '-beta', good, sign(key, NEW + '-beta', good, work), False, 'nothing newer'),
        ('no server', None, None, None, False, 'check failed'),
    ]
    server = http.server.ThreadingHTTPServer((HOST, 8765), Server)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    failed = 0
    for name, version, data, signature, installs, expected in cases:
        if version is None:
            server.shutdown()
            server.server_close()
        else:
            serve(version, data, signature)
        ok, log = attempt(work, old, new, installs, expected)
        failed += not ok
        print(('ok    ' if ok else 'FAILED'), name, '->', ' | '.join(log), flush=True)
    print(f'{len(cases) - failed} of {len(cases)} passed')
    return failed


def attempt(work, old, new, installs, expected):
    if SCHEDULED:
        return attempt_scheduled(old, new, installs)
    folder = tempfile.mkdtemp(dir=work)
    log = os.path.join(folder, 'update-log.txt')
    if MODE == 'windows':
        program = os.path.join(folder, 'Compactinator.exe')
        shutil.copy(old, program)
        os.chmod(program, 0o755)
        allowed = {'Compactinator.exe', 'update-log.txt'}
    else:
        program = bundle(old, OLD, folder) + '/Contents/MacOS/compactinator'
        allowed = {'Compactinator.app', 'update-log.txt'}
    start = lambda: subprocess.run([program], timeout=180, cwd=folder, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    start()
    lines = lambda: open(log).read().splitlines() if os.path.exists(log) else []
    done = lambda: any(l == f'started {NEW}' for l in lines()) and lines()[-1] in ('nothing newer',) if installs else True
    until = time.time() + 60
    while not done() and time.time() < until:
        time.sleep(0.5)
    if installs:
        # What the update left may still have been in use: the next start removes it.
        time.sleep(1)
        start()
    result = lines()
    same = open(program, 'rb').read() == open(new if installs else old, 'rb').read() if MODE == 'windows' \
        else (f'started {NEW}' in result) == installs
    if MODE == 'mac':
        same = same and subprocess.run(['codesign', '--verify', '--strict', program.split('/Contents/')[0]]).returncode == 0
    left = set(os.listdir(folder)) - allowed
    ok = same and not left and any(l.startswith(expected) for l in result) and (f'started {NEW}' in result) == installs
    return ok, result + ([f'left behind: {sorted(left)}'] if left else [])


def attempt_scheduled(old, new, installs):
    """As root: the copy launchd runs, in the place the app puts it."""
    assert os.geteuid() == 0, 'run as root, on a Mac that can be thrown away'
    program, state = INSTALLED + '/compactinator', INSTALLED + '/state'
    os.makedirs(state, mode=0o755, exist_ok=True)
    for f in (INSTALLED + '/update-log.txt', state + '/update-check'):
        if os.path.exists(f):
            os.remove(f)
    shutil.copy(old, program)
    os.chmod(program, 0o755)
    subprocess.run([program, '--scheduled'], timeout=180)
    result = open(INSTALLED + '/update-log.txt').read().splitlines()
    # Swapped in place and started again as the new version, in the same process.
    wanted = [f'started {OLD}', f'started {NEW}', f'carried on as {NEW}'] if installs else [f'started {OLD}', f'carried on as {OLD}']
    left = [f for f in ('state/update', 'state/update.zip', 'compactinator.new') if os.path.exists(f'{INSTALLED}/{f}')]
    return result == wanted and not left, result + ([f'left behind: {left}'] if left else [])


sys.exit(1 if main() else 0)
