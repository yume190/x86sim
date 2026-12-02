#!/usr/bin/env python3
"""serve.py routes with an explicit frozen web directory, for concurrent development benchmarks."""
import argparse
import importlib.util
from pathlib import Path
from http.server import ThreadingHTTPServer

here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('a64web_serve', here.parent / 'serve.py')
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)
ap = argparse.ArgumentParser(description=__doc__)
ap.add_argument('--root', required=True)
ap.add_argument('--web', required=True)
ap.add_argument('--port', type=int, default=8786)
a = ap.parse_args()
repo = here.parents[2]
server.Handler.mounts = {'/root': str(Path(a.root).resolve()), '/bin': str(here / 'build'),
    '/expected': str(repo / 'tools/a64sim/tests/expected'), '/frameworks': str(repo / 'host/simfb/arm64')}
server.Handler.web_dirs = [str(Path(a.web).resolve()), str(here.parent / 'build')]
http = ThreadingHTTPServer(('127.0.0.1', a.port), server.Handler)
http.daemon_threads = True
http.verbose = False
print(f'benchmark server http://127.0.0.1:{a.port}', flush=True)
try:
    http.serve_forever()
except KeyboardInterrupt:
    pass
finally:
    http.server_close()
