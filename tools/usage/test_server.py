import datetime as dt
import http.client
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

class UsageTest(unittest.TestCase):
    def test_deduplication_and_validation(self):
        with tempfile.TemporaryDirectory() as directory:
            env = dict(os.environ, HOME=directory)
            proc = subprocess.Popen([sys.executable, str(Path(__file__).with_name('server.py')), 'serve', '--port', '18769'], env=env)
            try:
                for _ in range(50):
                    try:
                        conn = http.client.HTTPConnection('127.0.0.1', 18769, timeout=1)
                        conn.connect()
                        break
                    except OSError:
                        time.sleep(.05)
                month = dt.datetime.now(dt.timezone.utc).strftime('%Y-%m')
                def send(data):
                    conn.request('POST', '/riscord-usage/v1/ping', json.dumps(data))
                    response = conn.getresponse()
                    response.read()
                    return response.status
                body = {'id': 'a'*64, 'month': month}
                self.assertEqual(send(body), 204)
                self.assertEqual(send(body), 204)
                self.assertEqual(send({'id': 'bad', 'month': month}), 400)
                stats = subprocess.check_output([sys.executable, str(Path(__file__).with_name('server.py')), 'stats'], env=env, text=True)
                self.assertEqual(stats.count('1 端末'), 2)
            finally:
                proc.terminate()
                proc.wait(timeout=5)

if __name__ == '__main__': unittest.main()
