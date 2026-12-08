# Parquet and Arrow fixtures

The GUI self-test's files (`src/self_test.rs`, the `parquet:` steps), written by pyarrow 21.0.0
rather than by BigText's own dependencies, so that the test reads what another writer produced:

| Fixture | What it is |
|---|---|
| `sales.parquet` | 30 000 rows in three row groups, Snappy, numbers delta-encoded and the city and tag dictionary-encoded (4.6 KB, 1.4 MB as CSV). Row n: `id` n, `city` Tashkent, Samarkand, Bukhara, Khiva in turn, `at` 2026-12-08T00:00:00Z plus n seconds (`timestamp[us, tz=UTC]`), `tags` `[n % 10]` (`list<int64>`), `amount` n × 0.25 (`decimal128(12, 2)`, stored as INT64). |
| `events.arrow` | An Arrow IPC file (Feather v2, LZ4 buffers): `id` 1, 2, 3 (`int32`), `msg` `a`, `b,c`, null. |

They were made with this script (`python make.py tests/columnar`):

```python
import datetime as dt
import decimal
import sys

import pyarrow as pa
import pyarrow.feather as feather
import pyarrow.parquet as pq

out = sys.argv[1]
n = 30_000
cities = ["Tashkent", "Samarkand", "Bukhara", "Khiva"]
base = dt.datetime(2026, 12, 8, tzinfo=dt.timezone.utc)
t = pa.table({
    "id": pa.array(range(n), pa.int64()),
    "city": pa.array([cities[i % 4] for i in range(n)]),
    "at": pa.array([base + dt.timedelta(seconds=i) for i in range(n)], pa.timestamp("us", tz="UTC")),
    "tags": pa.array([[i % 10] for i in range(n)], pa.list_(pa.int64())),
    "amount": pa.array([decimal.Decimal(i * 25).scaleb(-2) for i in range(n)], pa.decimal128(12, 2)),
}).replace_schema_metadata(None)
pq.write_table(
    t,
    out + "/sales.parquet",
    row_group_size=10_000,
    compression="snappy",
    use_dictionary=["city", "tags.list.element"],
    column_encoding={"id": "DELTA_BINARY_PACKED", "at": "DELTA_BINARY_PACKED", "amount": "DELTA_BINARY_PACKED"},
    store_decimal_as_integer=True,
    store_schema=False,
)
e = pa.table({"id": pa.array([1, 2, 3], pa.int32()), "msg": pa.array(["a", "b,c", None])})
feather.write_feather(e, out + "/events.arrow", compression="lz4")
```
