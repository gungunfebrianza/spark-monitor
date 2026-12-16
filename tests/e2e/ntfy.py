# Stand-in ntfy server: appends each alert to $E2E_DIR/ntfy.out.
import http.server, os, sys
out = os.path.join(os.environ["E2E_DIR"], "ntfy.out")
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        b = self.rfile.read(int(self.headers.get("content-length", 0)))
        open(out, "ab").write(b + b"\n")
        self.send_response(200); self.end_headers(); self.wfile.write(b"{}")
    def log_message(self, *a): pass
http.server.HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
