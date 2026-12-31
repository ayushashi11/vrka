# Load test for the example servers: python3 load.py PORT REQUESTS CONCURRENCY get|post|echo
import socket, sys, time, threading
port, n, conc, kind = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
def one():
    s = socket.create_connection(("127.0.0.1", port), timeout=5)
    if kind == "get":
        s.sendall(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"); want = b"Hello, World!"
    elif kind == "post":
        body = b"FAST_PARSER"
        s.sendall(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n\r\n" % len(body) + body); want = b"I WILL SHOUT FAST_PARSER BACK!"
    else:
        s.sendall(b"IONVM_ACTOR_ECHO_VERIFIED\n"); want = b"IONVM_ACTOR_ECHO_VERIFIED\n"
    data = b""
    while want not in data:
        chunk = s.recv(4096)
        if not chunk: break
        data += chunk
    s.close()
    return want in data
ok = [0]; bad = [0]; lock = threading.Lock()
def worker(k):
    for _ in range(k):
        try: r = one()
        except Exception: r = False
        with lock:
            if r: ok[0] += 1
            else: bad[0] += 1
t = time.time()
ts = [threading.Thread(target=worker, args=(n // conc,)) for _ in range(conc)]
[x.start() for x in ts]; [x.join() for x in ts]
d = time.time() - t
print(f"{ok[0]} ok, {bad[0]} failed, {ok[0]/d:.0f} req/s")
