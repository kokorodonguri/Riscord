#!/usr/bin/env python3
"""Monthly rotating device counts; bind only to loopback behind HTTPS."""
import argparse
import datetime as dt
import json
import re
import sqlite3
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

DB = Path.home() / '.local/share/riscord-usage/counts.sqlite3'

def connect():
    DB.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    db = sqlite3.connect(DB, timeout=10)
    db.execute('CREATE TABLE IF NOT EXISTS pings (day TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(day, id))')
    return db

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass  # No IP addresses in application logs.

    def do_POST(self):
        if self.path != '/riscord-usage/v1/ping':
            self.send_error(404); return
        try:
            length = int(self.headers.get('Content-Length', '0'))
            if not 0 < length <= 256: raise ValueError()
            body = json.loads(self.rfile.read(length))
            now = dt.datetime.now(dt.timezone.utc)
            if set(body) != {'id', 'month'} or body['month'] != now.strftime('%Y-%m') or not isinstance(body['id'], str) or not re.fullmatch('[0-9a-f]{64}', body['id']): raise ValueError()
            with connect() as db:
                db.execute('INSERT OR IGNORE INTO pings VALUES (?, ?)', (now.date().isoformat(), body['id']))
                db.execute('DELETE FROM pings WHERE day < ?', ((now.date() - dt.timedelta(days=92)).isoformat(),))
        except (ValueError, TypeError, json.JSONDecodeError):
            self.send_error(400); return
        self.send_response(204)
        self.end_headers()

    def do_GET(self):
        self.send_error(404)

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('action', choices=['serve', 'stats'])
    parser.add_argument('--port', type=int, default=18765)
    args = parser.parse_args()
    if args.action == 'serve':
        ThreadingHTTPServer(('127.0.0.1', args.port), Handler).serve_forever()
    else:
        with connect() as db:
            print('日別（UTC）')
            for day, count in db.execute('SELECT day, count(*) FROM pings GROUP BY day ORDER BY day DESC'):
                print(f'{day}: {count} 端末')
            print('\n月別（UTC）')
            for month, count in db.execute('SELECT substr(day,1,7), count(DISTINCT id) FROM pings GROUP BY 1 ORDER BY 1 DESC'):
                print(f'{month}: {count} 端末')

if __name__ == '__main__': main()
