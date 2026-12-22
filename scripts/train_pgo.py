"""Exercise the release binary against a local model with a disposable HOME.

Runs a short headless turn, then an interactive session that types, streams a
long reply and scrolls, which is where an open session spends its time.
"""

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pexpect

LONG_PROMPT = 'Please give me a long answer about the parser'
WHEEL_UP, WHEEL_DOWN = b'\x1b[<64;40;12M', b'\x1b[<65;40;12M'
PART = '''## Findings in part {n}

The **parser** reads `config.toml` first, then merges [the defaults](https://example.com/docs).
It is *lazy*: nothing is loaded until a caller asks for it, which keeps startup short.

- Read the file and check its version
- Merge the environment over it
  - Unknown keys raise a warning
1. Build the index
2. Write it back

```rust
fn load(path: &Path) -> Result<Config, Error> {{
    let text = std::fs::read_to_string(path)?; // part {n}
    Ok(toml::from_str(&text).map_err(|error| Error::Parse(error.to_string()))?)
}}
```

| Step | Time | Notes |
| ---- | ---: | ----- |
| read | 12 ms | cached after the first run |
| merge | 3 ms | grows with the number of keys |

'''


class Model(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"sample"}]}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        prompt = request['messages'][-1]
        if not request.get('tools') or self.server.streamed.is_set():
            # smelt also asks for a session title and for what the user may say next.
            self.reply([{'content': 'Parser findings'}], 'stop')
            return
        if prompt['role'] == 'user' and LONG_PROMPT in json.dumps(prompt['content']):
            words = ''.join(PART.format(n=n) for n in range(12)).split(' ')
            self.reply([{'content': word + ' '} for word in words], 'stop', 0.008)
            self.server.streamed.set()
            return
        if prompt['role'] == 'tool':
            delta = {'content': 'The sample prints `hello`.'}
            finish = 'stop'
        else:
            calls = [('read_file', {'file_path': 'sample.py'}), ('bash', {'command': 'cat sample.py'})]
            delta = {'tool_calls': [
                {'index': index, 'id': name, 'type': 'function',
                 'function': {'name': name, 'arguments': json.dumps(arguments)}}
                for index, (name, arguments) in enumerate(calls)
            ]}
            finish = 'tool_calls'
        self.reply([delta], finish)

    def reply(self, deltas, finish, pause=0):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for delta in deltas:
            self.send_choice(delta, None)
            time.sleep(pause)
        self.send_choice({}, finish)
        self.wfile.write(b'data: [DONE]\n\n')

    def send_choice(self, delta, finish):
        choice = {'index': 0, 'delta': delta, 'finish_reason': finish}
        self.wfile.write(f'data: {json.dumps({"choices": [choice]})}\n\n'.encode())


def drain(tui, seconds):
    """Read what smelt paints, so its writes never block."""
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        try:
            tui.read_nonblocking(65536, timeout=0.02)
        except pexpect.TIMEOUT:
            pass


def converse(tui, streamed):
    for key in LONG_PROMPT:
        tui.send(key)
        drain(tui, 0.02)
    tui.send(b'\r')
    deadline = time.monotonic() + 60
    while not streamed.is_set():
        if time.monotonic() > deadline:
            raise RuntimeError('The long reply never finished')
        drain(tui, 0.1)
    drain(tui, 1)
    for wheel in [WHEEL_UP] * 80 + [WHEEL_DOWN] * 80:
        tui.send(wheel)
        drain(tui, 0.01)


def train(binary, home, server):
    config = home / '.config/smelt/init.lua'
    config.parent.mkdir(parents=True)
    config.write_text(f'''
smelt.provider.register("local", {{ type = "openai-compatible", api_base = "http://127.0.0.1:{server.server_port}/v1", api_key_env = "MOCK_KEY", models = {{ "sample" }} }})
smelt.settings.defaults = {{ model = "local/sample", mode = "yolo" }}
smelt.settings.autoupgrade = "off"
''')
    (home / 'sample.py').write_text('print("hello")\n')
    env = dict(HOME=str(home), PATH=os.environ['PATH'], TERM='xterm-256color', MOCK_KEY='local')
    if 'LLVM_PROFILE_FILE' in os.environ:
        env['LLVM_PROFILE_FILE'] = os.environ['LLVM_PROFILE_FILE']
    subprocess.run([binary, '--headless', 'Explain sample.py'], cwd=home, env=env, check=True, timeout=30)
    with pexpect.spawn(str(binary), cwd=str(home), env=env, dimensions=(40, 120)) as tui:
        tui.expect_exact(b'sample')
        converse(tui, server.streamed)
        tui.send(b'/quit\r')
        tui.expect(pexpect.EOF)
    if tui.exitstatus != 0:
        raise RuntimeError('Interactive training failed')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        server.streamed = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        train(Path(sys.argv[1]).resolve(), Path(tmp), server)
