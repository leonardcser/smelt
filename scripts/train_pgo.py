"""Exercise the release binary against a local model with a disposable HOME."""

import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pexpect


class Model(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"sample"}]}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if request['messages'][-1]['role'] == 'tool':
            delta = {'content': 'The sample prints `hello`.'}
            finish = 'stop'
        else:
            function = {'name': 'read_file', 'arguments': '{"file_path":"sample.py"}'}
            delta = {'tool_calls': [{'index': 0, 'id': 'read', 'type': 'function', 'function': function}]}
            finish = 'tool_calls'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for content, reason in [(delta, None), ({}, finish)]:
            choice = {'index': 0, 'delta': content, 'finish_reason': reason}
            self.wfile.write(f'data: {json.dumps({"choices": [choice]})}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


def train(binary, home, port):
    config = home / '.config/smelt/init.lua'
    config.parent.mkdir(parents=True)
    config.write_text(f'''
smelt.provider.register("local", {{ type = "openai-compatible", api_base = "http://127.0.0.1:{port}/v1", api_key_env = "MOCK_KEY", models = {{ "sample" }} }})
smelt.settings.defaults = {{ model = "local/sample", mode = "yolo" }}
smelt.settings.autoupgrade = "off"
''')
    (home / 'sample.py').write_text('print("hello")\n')
    env = dict(HOME=str(home), PATH=os.environ['PATH'], TERM='xterm-256color', MOCK_KEY='local')
    subprocess.run([binary, '--headless', 'Explain sample.py'], cwd=home, env=env, check=True, timeout=30)
    with pexpect.spawn(str(binary), cwd=str(home), env=env, dimensions=(40, 120)) as tui:
        tui.expect_exact(b'sample')
        tui.send(b'/quit\r')
        tui.expect(pexpect.EOF)
    if tui.exitstatus != 0:
        raise RuntimeError('Interactive training failed')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp, HTTPServer(('127.0.0.1', 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        train(Path(sys.argv[1]).resolve(), Path(tmp), server.server_port)
