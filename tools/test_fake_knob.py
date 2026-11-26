import socket
import struct
import subprocess
import sys
import unittest
from pathlib import Path

from fake_knob import PROFILES, frame, s


class TcpRecoveryTest(unittest.TestCase):
    def test_reconnects_and_sends_a_fresh_hello_after_a_setup_timeout(self):
        script = Path(__file__).with_name("fake_knob.py")
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        with subprocess.Popen(
            [sys.executable, "-u", str(script), f"tcp:{port}", "--profile", "modern", "--setup-result", "timeout"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        ) as simulator:
            try:
                line = simulator.stdout.readline().strip()
                self.assertEqual(line, f"waiting for Detent on tcp port {port}...")
                hello = frame(0x01, struct.pack("<BI", 2, PROFILES["modern"]) + s("fake-0.2"))
                weather = frame(0x22, s("43.65") + s("-79.38"))
                for _ in range(2):
                    with socket.create_connection(("127.0.0.1", port), timeout=2) as client:
                        received = bytearray()
                        while len(received) < len(hello):
                            chunk = client.recv(len(hello) - len(received))
                            self.assertTrue(chunk)
                            received.extend(chunk)
                        self.assertEqual(received, hello)
                        client.sendall(weather)
                        client.settimeout(0.2)
                        with self.assertRaises(socket.timeout):
                            client.recv(1)
            finally:
                if simulator.poll() is None:
                    simulator.terminate()
                simulator.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
