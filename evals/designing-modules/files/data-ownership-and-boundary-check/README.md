# depot

Small warehouse & fulfillment app. One deployable, three developers.
Modules live under `shop/`: each module exposes its public API from `__init__.py`
and keeps implementation code under `<module>/internal/`.
Run tests with `python3 -m unittest`.
