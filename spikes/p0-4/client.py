"""Minimal SurrealDB HTTP /sql client (stdlib only) for the P0.4 spike."""
import base64, http.client, json

HOST, PORT = "127.0.0.1", 18004
USER, PASSWORD = "root", "root-p0-4"
NS, DB = "muster", "main"


class Db:
    def __init__(self, host=HOST, port=PORT):
        self.host, self.port = host, port
        self.conn = None
        tok = base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()
        self.headers = {
            "Authorization": "Basic " + tok,
            "Accept": "application/json",
            "Content-Type": "text/plain",
            "surreal-ns": NS,
            "surreal-db": DB,
        }

    def sql(self, text, timeout=30):
        """POST one script. Returns the list of statement results.
        Raises OSError/http.client.HTTPException on a transport failure."""
        try:
            if self.conn is None:
                self.conn = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
            self.conn.request("POST", "/sql", body=text.encode(), headers=self.headers)
            resp = self.conn.getresponse()
            body = resp.read()
        except (OSError, http.client.HTTPException):
            self.close()
            raise
        return json.loads(body)

    def close(self):
        if self.conn is not None:
            try:
                self.conn.close()
            finally:
                self.conn = None
