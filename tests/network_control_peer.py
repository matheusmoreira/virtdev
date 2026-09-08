"""Small real stream/QMP peer for the real systemd lifecycle test."""
import json
from pathlib import Path
import socket
import sys

runtime = Path(sys.argv[1])
network = socket.socket(socket.AF_UNIX)
network.connect(str(runtime/'network.sock'))
control = socket.socket(socket.AF_UNIX)
control.bind(str(runtime/'qmp.sock'))
control.listen()
while True:
    peer, _ = control.accept()
    with peer, peer.makefile('rb') as requests:
        peer.sendall(b'{"QMP":{"version":{"qemu":{"major":11,"minor":0,"micro":0}},"capabilities":[]}}\n')
        for line in requests:
            request = json.loads(line)
            result = {'status': 'running', 'running': True} if request['execute'] == 'query-status' else {}
            peer.sendall(json.dumps({'return': result, 'id': request['id']}).encode()+b'\n')
            if request['execute'] == 'query-status': break
