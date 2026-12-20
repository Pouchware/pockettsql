Start the [in-memory server](/docs/quick-start/) in another terminal. This example uses the demo credentials on loopback only.

## Prepare a virtual environment

Run these commands in a POSIX shell with Python 3.12.

```bash
python3 -m venv .venv
. .venv/bin/activate
python -m pip install python-tds==1.17.1
```

## Bind a value

Save this as `check_db.py` and run `python check_db.py`. The driver binds the tuple to the placeholder. Keep user input out of the SQL string.

```python
import pytds

with pytds.connect("127.0.0.1", port=14333, database="master",
                   user="sa", password="LocalDemo42!", autocommit=True,
                   login_timeout=3) as db:
    with db.cursor() as cursor:
        cursor.execute("SELECT %s AS answer", (42,))
        assert cursor.fetchone() == (42,)
```

## Test boundaries

This checks connection setup and parameter binding. Autocommit makes each write independent. If your application relies on rollback, repeat its actual transaction sequence on [both engines](/compare/sql-server/).
