# The server's end of playr's encrypted link (see via_relay.rs for the protocol). playr sends this
# over ssh and runs it there; it ends when playr closes its input. Only Python's standard library
# and the OpenSSL that comes with it are used.
import ctypes, ctypes.util, hashlib, hmac, os, re, selectors, socket, struct, sys, threading

WAIT = 20
MAX_FRAME = 65536
FIRST = 258


def crypto():
    for name in ("libcrypto.so.3", "libcrypto.so.1.1", ctypes.util.find_library("crypto")):
        try:
            lib = ctypes.CDLL(name) if name else None
            if lib is not None:
                lib.EVP_aes_256_gcm.restype = lib.EVP_CIPHER_CTX_new.restype = ctypes.c_void_p
                return lib
        except (OSError, AttributeError):
            pass
    sys.exit("the server has no OpenSSL library, which the encrypted link needs")


LIB = crypto()


class Cipher:
    def __init__(self, key, encrypt):
        self.encrypt = encrypt
        self.count = 0
        self.ctx = ctypes.c_void_p(LIB.EVP_CIPHER_CTX_new())
        self.init = LIB.EVP_EncryptInit_ex if encrypt else LIB.EVP_DecryptInit_ex
        if self.init(self.ctx, ctypes.c_void_p(LIB.EVP_aes_256_gcm()), None, key, None) != 1:
            raise OSError("AES is not available")

    def __del__(self):
        LIB.EVP_CIPHER_CTX_free(self.ctx)

    def run(self, data):
        nonce = struct.pack(">IQ", 0, self.count)
        self.count += 1
        tag = ctypes.create_string_buffer(16)
        if not self.encrypt:
            if len(data) < 16:
                raise OSError("short frame")
            data, tag.raw = data[:-16], data[-16:]
        out = ctypes.create_string_buffer(len(data) + 16)
        n = ctypes.c_int(0)
        update, final = (LIB.EVP_EncryptUpdate, LIB.EVP_EncryptFinal_ex) if self.encrypt else (LIB.EVP_DecryptUpdate, LIB.EVP_DecryptFinal_ex)
        ok = self.init(self.ctx, None, None, None, nonce) == 1
        # Without data the call would mean "no more data" to some versions.
        if data:
            ok = ok and update(self.ctx, out, ctypes.byref(n), data, len(data)) == 1
        if not self.encrypt:
            ok = ok and LIB.EVP_CIPHER_CTX_ctrl(self.ctx, 0x11, 16, tag) == 1
        rest = ctypes.create_string_buffer(16)
        ok = ok and final(self.ctx, rest, ctypes.byref(n)) == 1
        if self.encrypt:
            ok = ok and LIB.EVP_CIPHER_CTX_ctrl(self.ctx, 0x10, 16, tag) == 1
        if not ok:
            raise OSError("bad frame")
        return out.raw[:len(data)] + (tag.raw if self.encrypt else b"")


def read(conn, size):
    data = b""
    while len(data) < size:
        part = conn.recv(size - len(data))
        if not part:
            raise OSError("closed")
        data += part
    return data


def read_frame(conn, cipher):
    size = struct.unpack(">I", read(conn, 4))[0]
    if size > MAX_FRAME + 16:
        raise OSError("long frame")
    return cipher.run(read(conn, size))


def send_frame(conn, cipher, data):
    sealed = cipher.run(data)
    conn.sendall(struct.pack(">I", len(sealed)) + sealed)


def close(conn):
    try:
        conn.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass


def reset_on_close(conn, on):
    conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("HH" if os.name == "nt" else "ii", on, 0))


def connect(host, port):
    if not host:
        return 1, None
    try:
        return 0, socket.create_connection((host, port), WAIT)
    except socket.gaierror:
        return 4, None
    except ConnectionRefusedError:
        return 5, None
    except (OSError, ValueError):
        return 1, None


def serve(conn, key):
    target = None
    try:
        conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        conn.settimeout(WAIT)
        mine = os.urandom(32)
        conn.sendall(mine)
        both = read(conn, 32) + mine
        derive = lambda label: hmac.new(key, label + both, hashlib.sha256).digest()
        up, down = Cipher(derive(b"playr up"), False), Cipher(derive(b"playr down"), True)
        first = read_frame(conn, up)
        if len(first) != FIRST:
            return
        host = first[1:1 + first[0]].decode()
        reply, target = connect(host, struct.unpack(">H", first[256:])[0])
        send_frame(conn, down, bytes([reply]))
        if target is None:
            return
        target.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        conn.settimeout(None)
        target.settimeout(None)
        # A broken upload must not look like a finished one, so the site's end is never shut down
        # for it, which would; the wait for the site looks at `broken` instead.
        reset_on_close(target, 1)
        broken = []

        def upload():
            try:
                while True:
                    data = read_frame(conn, up)
                    if not data:
                        # First: after the shutdown the site may be gone, and the option refused.
                        reset_on_close(target, 0)
                        target.shutdown(socket.SHUT_WR)
                        return
                    target.sendall(data)
            except OSError:
                broken.append(1)
                close(conn)

        sender = threading.Thread(target=upload, daemon=True)
        sender.start()
        try:
            with selectors.DefaultSelector() as waiting:
                waiting.register(target, selectors.EVENT_READ)
                while True:
                    ready = waiting.select(0.2)
                    if broken:
                        break
                    if not ready:
                        continue
                    data = target.recv(MAX_FRAME)
                    send_frame(conn, down, data)
                    if not data:
                        break
        except OSError:
            close(conn)
        sender.join()
    except (OSError, UnicodeError):
        pass
    finally:
        for s in (conn, target):
            if s is not None:
                s.close()


def key_id(key):
    return hashlib.sha256(b"playr key id" + key).hexdigest()[:32]


def stored(path, wanted):
    try:
        with open(path) as f:
            key = bytes.fromhex(f.read().strip())
        return key if len(key) == 32 and key_id(key) == wanted else None
    except (OSError, ValueError):
        return None


def store(path, key):
    folder = os.path.dirname(path)
    os.makedirs(folder, mode=0o700, exist_ok=True)
    os.chmod(folder, 0o700)
    part = "%s.%d" % (path, os.getpid())
    fd = os.open(part, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        f.write(key.hex() + "\n")
    os.replace(part, path)


def say(line):
    print("playr-relay " + line, flush=True)


def main():
    wanted = r.readline().decode().strip()
    if not re.fullmatch("[0-9a-f]{32}", wanted):
        sys.exit("the key's name is malformed")
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
    path = os.path.join(config, "playr", "keys", wanted + ".key")
    key = stored(path, wanted)
    if key is None:
        say("need")
        try:
            key = bytes.fromhex(r.readline().decode().strip())
        except ValueError:
            key = b""
        if len(key) != 32 or key_id(key) != wanted:
            sys.exit("the key arrived damaged")
        try:
            store(path, key)
        except OSError as e:
            sys.exit("the server could not keep the key: %s" % e)
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(128)

    def accept():
        while True:
            try:
                conn = listener.accept()[0]
            except OSError:
                continue
            threading.Thread(target=serve, args=(conn, key), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    say("port %d" % listener.getsockname()[1])
    r.read()
    os._exit(0)


main()
