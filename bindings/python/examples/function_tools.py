#!/usr/bin/env python3
"""Functions of yours as tools: an agent that answers from a database.

What a model gets to know about a function is its docstring and its type hints.
Its arguments are checked before it is called, and what it returns arrives as
data.

    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python function_tools.py "Which city do we earn the most in?"
"""

import sqlite3
import sys

import kerness

# A gameplan is a name, a path, or the text itself, as here.
ANALYST = """---
name: analyst
result:
  answer: {type: str, description: The answer in one sentence.}
---

You answer questions about a shop from its database. Look at the tables before
you query them, and close with the query that your answer rests on.
"""

SHOP = """
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, city TEXT);
CREATE TABLE orders (customer INTEGER REFERENCES customers, cents INTEGER, day TEXT);
INSERT INTO customers VALUES (1, 'Ada', 'Turin'), (2, 'Grace', 'Boston'), (3, 'Linus', 'Turin');
INSERT INTO orders VALUES (1, 4200, '2026-11-02'), (1, 1250, '2026-11-20'),
    (2, 9900, '2026-11-20'), (3, 7300, '2026-12-01'), (2, 1500, '2026-12-03');
"""

READING = {sqlite3.SQLITE_SELECT, sqlite3.SQLITE_READ, sqlite3.SQLITE_FUNCTION}


def main() -> None:
    shop = sqlite3.connect(":memory:")
    shop.executescript(SHOP)
    # The model writes the queries. From here on, reading is all that one can do.
    shop.set_authorizer(
        lambda action, *_: sqlite3.SQLITE_OK if action in READING else sqlite3.SQLITE_DENY
    )

    def tables() -> list[str]:
        """List the tables of the shop, each as the statement that created it."""
        found = shop.execute("SELECT sql FROM sqlite_master WHERE type = 'table'")
        return [statement for (statement,) in found]

    def query(sql: str) -> list[dict]:
        """Run a SELECT statement, and get the first 50 rows.

        Args:
            sql: One statement, in the dialect of SQLite.
        """
        rows = shop.execute(sql)
        names = [column[0] for column in rows.description]
        return [dict(zip(names, row)) for row in rows.fetchmany(50)]

    question = " ".join(sys.argv[1:]) or "Who spent the most, and in which month?"
    result = kerness.run(ANALYST, question, tools=[tables, query], memory=None)

    print("\nIn short:", result.fields["answer"])


if __name__ == "__main__":
    main()
