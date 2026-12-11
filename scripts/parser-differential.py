"""Differential test of the log parser: Python (the reference) and Rust must read the same rows.

    make <dir>   writes log files with the awkward cases (line ends, invalid UTF-8, odd white space, multi-line
                 messages, gzip) and what the Python parser makes of each, in batches of 3, to <dir>/answers.json

`rust/server/tests/python_parser.rs` parses the same files and compares. Run from backend/:
    PYTHONPATH=. uv run --locked python ../scripts/parser-differential.py make <dir>
"""

import gzip
import json
import sys
from pathlib import Path

from app.parsing.cpi_log import iter_log_batches

BATCH_SIZE = 3


def line(ts="2026-01-15 08:00:00", level="INFO", logger="com.example.Logger", thread="Camel (Demo_Flow) thread 1 - x",
         message="hello", ip="192.0.2.10", node="1") -> bytes:  # fmt: skip
    return f"{ts}#+0000#{level}#{logger}#anonymous#{thread}#cat#na#na#na#na#{message}#-#{ip}#{node}".encode()


def cases() -> dict[str, bytes]:
    plain = b"\n".join(line(ts=f"2026-01-15 08:{i:02d}:00", message=f"msg {i}") for i in range(10)) + b"\n"
    return {
        "plain": plain,
        "no-final-newline": plain.rstrip(b"\n"),
        "crlf": plain.replace(b"\n", b"\r\n"),
        "lone-cr": plain.replace(b"\n", b"\r"),
        "mixed-line-ends": line(message="a") + b"\r\n" + line(message="b") + b"\r" + line(message="c") + b"\n",
        "garbage-first": b"garbage\n\n" + plain,
        "only-garbage": b"one\ntwo\n",
        "continuations": line(message="boom") + b"\nat A.b(A.java:1)\n\n\tat C\n" + line(message="next") + b"\n",
        "threads": b"\n".join(
            line(thread=t)
            for t in (
                "Camel (Demo_Flow) thread 35 - timer://Demo_Flow",
                "scheduler-Demo_Poll_Worker-1",
                "1737238118820-Demo_Order_to_S4_Worker-3",
                "123-Demo_Plain",
                "http-nio-8080-exec-5",
                "  padded  ",
                "",
                "Camel ()",
                "scheduler-",
                "42-",
            )
        )
        + b"\n",
        "white-space": line(level="\x1cINFO\x1f", message=" msg ", node="\u00852") + b"\n",
        "invalid-utf8": line(message="caf").replace(b"caf", b"caf\xe9") + b"\n" + b"\xff\xfe broken\n",
        "unicode": line(message="Grüße 日本語 \U0001f600") + b"\n",
        "empty-fields": b"2026-01-15 08:00:00#+0000####anon####na#na#na#na##-##\n",
        "hash-in-message": line(message="a#b#c") + b"\n",
        "bom": b"\xef\xbb\xbf" + plain,
        "gzip": gzip.compress(plain),
        "gzip-two-members": gzip.compress(plain[:200]) + gzip.compress(plain[200:]),
        "empty": b"",
    }


def parsed(path: Path) -> dict:
    batches = []
    for rows, unparsed in iter_log_batches("t", "trace", path, BATCH_SIZE):
        batches.append({"rows": [list(r[3:]) for r in rows], "unparsed": [list(u) for u in unparsed]})
    return {"batches": batches}


def make(directory: Path) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    answers = {}
    for name, data in cases().items():
        path = directory / f"{name}.log"
        path.write_bytes(data)
        answers[name] = parsed(path)
    (directory / "answers.json").write_text(json.dumps(answers, ensure_ascii=False))
    print(f"{len(answers)} files in {directory}")


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] != "make":
        raise SystemExit(__doc__)
    make(Path(sys.argv[2]))
