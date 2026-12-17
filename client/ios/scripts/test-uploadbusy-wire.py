#!/usr/bin/env python3
"""Fresh f571 server + byte-forwarding observer; never synthesizes app responses.
Capture only upload method/path, status and busy body (no credentials/payload).
Each direction parses framing to avoid confusing a payload for a request header.
"""
import asyncio, json, os, pathlib, re, subprocess, sys, tempfile, time
# Run from the client checkout after build-for-testing. Use a fresh output directory
# (server state is deliberately not shared across cases). See uploadbusy-wire.md.
ROOT = pathlib.Path(os.environ['SSYNC_TEST_OUTPUT']).resolve()
SERVER = os.environ['SSYNC_UPLOADBUSY_SERVER']
SIMULATOR = os.environ['SSYNC_SIM_ID']
DERIVED_DATA = os.environ.get('SSYNC_DERIVED_DATA', str(ROOT/'DerivedData'))
TAG, CASE, UPLOAD_PATH = sys.argv[1:4]
(ROOT/'server').mkdir(parents=True, exist_ok=True)
(ROOT/'logs').mkdir(exist_ok=True)
assert not (ROOT/'server'/f'run-{TAG}').exists(), 'use fresh server state'
(ROOT/'server/ops-limits.toml').write_text('''[limits]
requests_per_second = 100
request_burst = 100
global_requests_per_second = 100
global_request_burst = 100
auth_denials_per_second = 10
auth_denial_burst = 10
uploads_per_credential = 1
uploads_global = 1
''')
(ROOT/'server/tokens').write_text('ssync-named-tokens 1\nrevision 1\nuploadbusy rw UPLOADBUSY-rw-bearer-0123456789_abcdefghij\n')
(ROOT/'server/tokens').chmod(0o600)
EVENTS = []
class Observer:
    def __init__(self, direction, conn):
        self.direction, self.conn = direction, conn
        self.buffer = b''; self.remaining = 0; self.chunked = False; self.chunk_remaining = None
        self.busy = False; self.body = b''; self.header_started = None
    def feed(self, data):
        received_at = time.monotonic()
        self.buffer += data
        while self.buffer:
            if self.remaining:
                n = min(self.remaining, len(self.buffer))
                if self.busy: self.body += self.buffer[:n]
                self.buffer = self.buffer[n:]; self.remaining -= n
                if not self.remaining and self.busy:
                    emit(dict(kind='busy_body', conn=self.conn, body=json.loads(self.body)))
                    self.busy = False
                continue
            if self.chunked:
                if self.chunk_remaining is None:
                    if b'\r\n' not in self.buffer: return
                    line, self.buffer = self.buffer.split(b'\r\n', 1)
                    self.chunk_remaining = int(line.split(b';')[0],16)+2
                if len(self.buffer) < self.chunk_remaining: return
                terminal = self.chunk_remaining == 2
                self.buffer = self.buffer[self.chunk_remaining:]; self.chunk_remaining = None
                if terminal: self.chunked = False
                continue
            # Timestamp the first observed header bytes, not completion of a potentially
            # fragmented header (which could conceal an early retry).
            if self.header_started is None: self.header_started = received_at
            if b'\r\n\r\n' not in self.buffer: return
            header_time = self.header_started; self.header_started = None
            head, self.buffer = self.buffer.split(b'\r\n\r\n',1)
            lines = head.decode('latin1').split('\r\n'); first = lines[0]
            headers = dict((k.lower(),v.strip()) for k,v in (l.split(':',1) for l in lines[1:]))
            if self.direction == 'request':
                method, path, _ = first.split(' ',2)
                if method in ('PUT','POST'): emit(dict(kind='request',conn=self.conn,method=method,path=path,time=header_time))
            elif first.split(' ')[1] == '429':
                emit(dict(kind='429',conn=self.conn,retry_after=headers.get('retry-after')))
                self.busy = True; self.body = b''
            elif self.direction == 'response':
                emit(dict(kind='status',conn=self.conn,status=int(first.split(' ')[1]))) if any(e.get('conn')==self.conn and e.get('path') in ('/v1/blobs/batch','/v1/log') for e in EVENTS) else None
            self.remaining = int(headers.get('content-length','0'))
            self.chunked = headers.get('transfer-encoding','').lower() == 'chunked'
def emit(e):
    e.setdefault('time', time.monotonic()); EVENTS.append(e)
    print(json.dumps(e),flush=True)
async def main():
    with tempfile.TemporaryDirectory(prefix='ssync-ub-') as short_dir, open(ROOT/'server'/f'{TAG}.log','w') as log:
        p = subprocess.Popen([SERVER,'--data-dir',str(pathlib.Path(short_dir)/'data'),'--listen','127.0.0.1:0','--enable-limits','--ops-stats','--ops-config-file',str(ROOT/'server/ops-limits.toml'),'--named-tokens-file',str(ROOT/'server/tokens'),'--audit-json'],stdout=log,stderr=subprocess.STDOUT)
        try:
            for _ in range(100):
                text=(ROOT/'server'/f'{TAG}.log').read_text(); m=re.search(r'127\.0\.0\.1:(\d+)',text)
                if m: break
                if p.poll() is not None: raise RuntimeError(text)
                await asyncio.sleep(.1)
            else: raise RuntimeError('no server port')
            port=int(m[1]); serial=0
            async def accept(reader,writer):
                nonlocal serial
                serial+=1; conn=serial
                upstream, sink=await asyncio.open_connection('127.0.0.1',port)
                async def pump(src,dst,direction):
                    observer=Observer(direction,conn)
                    try:
                        while data:=await src.read(65536):
                            try: observer.feed(data)
                            except Exception as exc:
                                emit(dict(kind='observer_error', conn=conn, error=type(exc).__name__))
                                observer = Observer(direction, conn)
                            dst.write(data); await dst.drain()
                    finally: dst.close()
                await asyncio.gather(pump(reader,sink,'request'),pump(upstream,writer,'response'),return_exceptions=True)
            relay=await asyncio.start_server(accept,'127.0.0.1',0)
            relay_port=relay.sockets[0].getsockname()[1]
            async def trace(reader, writer):
                try:
                    await reader.readuntil(b'\r\n\r\n')
                    body = json.dumps(EVENTS).encode()
                    writer.write(b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: ' + str(len(body)).encode() + b'\r\n\r\n' + body)
                    await writer.drain()
                finally:
                    writer.close()
            control = await asyncio.start_server(trace, '127.0.0.1', 0)
            control_port = control.sockets[0].getsockname()[1]
            env=dict(os.environ,TEST_RUNNER_SSYNC_UPLOADBUSY_URL=f'http://127.0.0.1:{relay_port}',TEST_RUNNER_SSYNC_UPLOADBUSY_TOKEN='UPLOADBUSY-rw-bearer-0123456789_abcdefghij',TEST_RUNNER_SSYNC_UPLOADBUSY_PASSWORD='r4-test-only',TEST_RUNNER_SSYNC_UPLOADBUSY_TRACE_URL=f'http://127.0.0.1:{control_port}/trace')
            args=['xcodebuild','test-without-building','-project','ios/SsyncIOSApp/SsyncIOS.xcodeproj','-scheme','SsyncIOS','-derivedDataPath',DERIVED_DATA,'-destination',f'platform=iOS Simulator,id={SIMULATOR}','-parallel-testing-enabled','NO','-collect-test-diagnostics','never','-only-testing:SsyncIOSIntegrationTests/UploadBusyRealServerTests/'+CASE,'-resultBundlePath',str(ROOT/'logs'/f'{TAG}.xcresult'),'CODE_SIGNING_ALLOWED=NO']
            with open(ROOT/'logs'/f'{TAG}.log','w') as out:
                x=await asyncio.create_subprocess_exec(*args,env=env,stdout=out,stderr=subprocess.STDOUT)
                try: status=await asyncio.wait_for(x.wait(),240)
                except TimeoutError:
                    x.kill(); await x.wait(); raise
            relay.close(); await relay.wait_closed()
            control.close(); await control.wait_closed()
            print('xcode exit',status,flush=True)
            assert not any(e['kind']=='observer_error' for e in EVENTS), 'observer error'
            refusals=[e for e in EVENTS if e['kind']=='429']
            assert len(refusals)==1, 'exactly one real refusal required'
            if CASE == 'testUploadBusySuspendsOneShotUploadAndResumesWhenServerAdmits':
                UPLOAD_MATCH = lambda e: e['method']=='PUT' and e['path'].startswith('/v1/blobs/')
            else:
                UPLOAD_MATCH = lambda e: e['method']=='POST' and e['path']==UPLOAD_PATH
            uploads=[e for e in EVENTS if e['kind']=='request' and UPLOAD_MATCH(e)]
            assert len(uploads)==2, uploads
            bodies=[e for e in EVENTS if e['kind']=='busy_body']
            assert len(bodies)==1, bodies
            refusal, body = refusals[0], bodies[0]
            assert uploads[0]['conn']==refusal['conn']==body['conn']
            assert uploads[0]['time'] <= refusal['time'] <= body['time'] <= uploads[1]['time']
            assert refusal['retry_after']=='1' and body['body']['error']['code']=='upload_busy'
            elapsed=uploads[1]['time']-body['time']
            print(f"refusal 1 body -> resumed {uploads[1]['method']} {uploads[1]['path']}: {elapsed:.9f}s",flush=True)
            assert status==0
            print('QUALIFICATION PASS',flush=True)
        finally:
            p.terminate(); p.wait(timeout=10)
asyncio.run(main())
