"""A small client of the Debug Adapter Protocol, with the capabilities that Zed announces.

    python3 dap_client.py SESSION

runs the program of a session, continues when it stops, and prints the stops and the output as JSON. SESSION is JSON
with the command, arguments, environment and launch configuration made by the debug adapter in Rust.
"""

import json
import os
import re
import subprocess
import sys
import threading
import time

CAPABILITIES = {
    "clientID": "zed",
    "clientName": "Zed",
    "adapterID": "Pascal",
    "linesStartAt1": True,
    "columnsStartAt1": True,
    "pathFormat": "path",
    "supportsVariableType": True,
    "supportsVariablePaging": False,
    "supportsRunInTerminalRequest": True,
    "supportsMemoryReferences": True,
    "supportsProgressReporting": False,
    "supportsInvalidatedEvent": False,
    "supportsStartDebuggingRequest": True,
}


class RequestFailed(Exception):
    pass


class DapClient:
    def __init__(self, command, environment=None):
        self.process = subprocess.Popen(
            command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=environment
        )
        self.changed = threading.Condition()
        self.sequence = 0
        self.responses = {}
        self.events = []
        self.next_event = 0
        self.output = []
        self.errors = []
        self.is_closed = False
        self.on_request = None
        threading.Thread(target=self._read_errors, daemon=True).start()
        threading.Thread(target=self._read_messages, daemon=True).start()

    def _read_errors(self):
        for line in self.process.stderr:
            self.errors.append(line.decode("utf-8", "replace"))

    def _read_messages(self):
        while (message := self._read_message()) is not None:
            with self.changed:
                if message["type"] == "response":
                    self.responses[message["request_seq"]] = message
                elif message["type"] == "event":
                    if message["event"] == "output":
                        self.output.append((message["body"].get("category"), message["body"].get("output", "")))
                    self.events.append(message)
                elif self.on_request:
                    threading.Thread(target=self.on_request, args=(message,), daemon=True).start()
                self.changed.notify_all()
        with self.changed:
            self.is_closed = True
            self.changed.notify_all()

    def _read_message(self):
        length = None
        while line := self.process.stdout.readline():
            header = re.match(rb"Content-Length:\s*(\d+)", line)
            if header:
                length = int(header.group(1))
            elif not line.strip() and length is not None:
                return json.loads(self.process.stdout.read(length))
        return None

    def _write(self, message):
        data = json.dumps(message).encode()
        self.process.stdin.write(b"Content-Length: %d\r\n\r\n%s" % (len(data), data))
        self.process.stdin.flush()

    def send(self, command, **arguments):
        self.sequence += 1
        self._write({"seq": self.sequence, "type": "request", "command": command, "arguments": arguments})
        return self.sequence

    def respond(self, request, body):
        self.sequence += 1
        self._write(
            {
                "seq": self.sequence,
                "type": "response",
                "request_seq": request["seq"],
                "command": request["command"],
                "success": True,
                "body": body,
            }
        )

    def wait_for(self, sequence, timeout=30):
        end = time.monotonic() + timeout
        with self.changed:
            while sequence not in self.responses:
                remaining = end - time.monotonic()
                if remaining <= 0 or self.is_closed:
                    raise RequestFailed("no response: %s" % "".join(self.errors)[-2000:])
                self.changed.wait(remaining)
            response = self.responses[sequence]
        if not response["success"]:
            error = (response.get("body") or {}).get("error") or {}
            raise RequestFailed(response.get("message") or error.get("format") or str(response.get("body")))
        return response.get("body") or {}

    def request(self, command, **arguments):
        return self.wait_for(self.send(command, **arguments))

    def wait_for_event(self, *names, timeout=30):
        """The next event with one of the names, or None."""
        end = time.monotonic() + timeout
        with self.changed:
            while True:
                while self.next_event < len(self.events):
                    event = self.events[self.next_event]
                    self.next_event += 1
                    if event["event"] in names:
                        return event
                remaining = end - time.monotonic()
                if remaining <= 0 or self.is_closed:
                    return None
                self.changed.wait(remaining)

    def text_of(self, *categories):
        return "".join(text for category, text in self.output if not categories or category in categories)

    def close(self):
        try:
            self.request("disconnect", terminateDebuggee=True)
        except (OSError, RequestFailed):
            pass
        try:
            self.process.wait(2)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
            try:
                stream.close()
            except OSError:
                pass


def run(session):
    environment = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1", **session["environment"]}
    client = DapClient([session["command"], *session["arguments"]], environment)
    stops = []
    try:
        capabilities = client.request("initialize", **CAPABILITIES)
        filters = capabilities.get("exceptionBreakpointFilters", [])
        launch = client.send("launch", **session["configuration"])
        if client.wait_for_event("initialized") is None:
            client.wait_for(launch, timeout=1)
        enabled = [filter["filter"] for filter in filters if filter.get("default")]
        client.request("setExceptionBreakpoints", filters=enabled)
        client.request("configurationDone")
        client.wait_for(launch)
        while (event := client.wait_for_event("stopped", "terminated")) and event["event"] == "stopped":
            stops.append(event["body"])
            client.send("continue", threadId=event["body"]["threadId"])
    finally:
        client.close()
    return {"stops": stops, "output": client.text_of()}


if __name__ == "__main__":
    print(json.dumps(run(json.loads(sys.argv[1]))))
