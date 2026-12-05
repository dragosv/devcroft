"""CONNECT proxy that allows everything and logs each requested host:port."""
import socket, sys, threading, select
port, log = int(sys.argv[1]), sys.argv[2]
lock = threading.Lock()
def pipe(a, b):
    try:
        while True:
            r, _, _ = select.select([a, b], [], [], 300)
            if not r: return
            for s in r:
                d = s.recv(65536)
                if not d: return
                (b if s is a else a).sendall(d)
    except OSError: pass
    finally: a.close(); b.close()
def handle(c):
    try:
        hdr = b""
        while b"\r\n\r\n" not in hdr:
            d = c.recv(4096)
            if not d: return
            hdr += d
        line = hdr.split(b"\r\n")[0].decode()
        method, target = line.split()[:2]
        with lock: open(log, "a").write(f"{method} {target}\n")
        if method != "CONNECT":
            c.sendall(b"HTTP/1.1 405 only CONNECT\r\n\r\n"); c.close(); return
        h, p = target.rsplit(":", 1)
        u = socket.create_connection((h, int(p)), timeout=30)
        c.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        pipe(c, u)
    except Exception as e:
        try: c.close()
        except OSError: pass
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", port)); s.listen(64)
while True:
    c, _ = s.accept(); threading.Thread(target=handle, args=(c,), daemon=True).start()
