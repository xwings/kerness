#!/usr/bin/env python3
"""A debate that is sent to a Telegram chat while it goes on.

Kerness ships no Telegram channel. A chat is an interface that belongs to the
program using the framework, so this file has a `TelegramChannel` of its own: a
`Channel` with its two methods. Slack, a webhook or a database look the same.

    pip install python-telegram-bot
    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    export TELEGRAM_BOT_TOKEN=... TELEGRAM_CHAT_ID=...
    python telegram_debate.py
"""

import asyncio
import logging
import os
import sys

import kerness


class TelegramChannel(kerness.Channel):
    """Sends messages to a Telegram chat.

    A message that does not get through is logged and not raised. Wrapped in a
    `MultiChannel` it would be caught anyway, and on its own a dropped connection
    is no reason to give up a run in the middle of a turn.
    """

    def __init__(self, token: str, chat_id: int | str) -> None:
        from telegram import Bot

        self._bot = Bot(token=token)
        self._chat_id = chat_id

    def send(self, sender: str, message: str) -> None:
        from telegram.error import TelegramError

        async def _send() -> None:
            await self._bot.send_message(
                chat_id=self._chat_id,
                text=f"[{sender}] {message}",
                disable_web_page_preview=True,
            )

        try:
            asyncio.run(_send())
        except (TelegramError, RuntimeError) as exc:
            logging.warning("TelegramChannel send failed: %s", exc)


def main() -> None:
    token = os.environ.get("TELEGRAM_BOT_TOKEN", "")
    chat_id = os.environ.get("TELEGRAM_CHAT_ID", "")
    if not token or not chat_id:
        sys.exit("Set TELEGRAM_BOT_TOKEN and TELEGRAM_CHAT_ID first.")

    both = kerness.MultiChannel(
        kerness.ConsoleChannel(), TelegramChannel(token=token, chat_id=int(chat_id))
    )
    result = kerness.run(
        "debate", "Should AI systems be open source by default?", channel=both
    )

    print("\nIn short:", result.fields["summary"])


if __name__ == "__main__":
    main()
