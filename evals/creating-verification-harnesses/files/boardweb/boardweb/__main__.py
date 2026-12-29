import argparse

from .server import serve


def main() -> None:
    parser = argparse.ArgumentParser(prog="boardweb")
    sub = parser.add_subparsers(dest="cmd", required=True)
    srv = sub.add_parser("serve")
    srv.add_argument("--port", type=int, default=8790)
    srv.add_argument("--data", default="./data")
    args = parser.parse_args()
    if args.cmd == "serve":
        serve(args.port, args.data)


if __name__ == "__main__":
    main()
