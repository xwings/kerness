#!/usr/bin/env python3
"""Texas Hold'em, played by three models and dealt by a program.

Two things that a prompt cannot promise are done in code here. The cards are
dealt fairly, and nobody sees anybody else's: `my_cards` is told who asks. The
rest, from the table talk to the referee, is in the harness file next to this one.

    export KERNESS_MODEL=anthropic/claude-opus-5-6 ANTHROPIC_API_KEY=sk-ant-...
    python texas_holdem_three_players.py
"""

import json
import random
from collections import Counter
from itertools import combinations
from pathlib import Path

import kerness

RANKS = "23456789TJQKA"
SUITS = "♠♥♦♣"
BEATS = [
    "high card", "a pair", "two pairs", "three of a kind", "a straight",
    "a flush", "a full house", "four of a kind", "a straight flush",
]


def strength(five: tuple[str, ...]) -> tuple[int, list[int]]:
    """What a hand of five is worth, as something that compares."""
    ranks = sorted((RANKS.index(card[0]) for card in five), reverse=True)
    if ranks == [12, 3, 2, 1, 0]:
        ranks = [3, 2, 1, 0, -1]  # The ace counts as one.
    flush = len({card[1] for card in five}) == 1
    straight = ranks == list(range(ranks[0], ranks[0] - 5, -1))
    groups = sorted(((count, rank) for rank, count in Counter(ranks).items()), reverse=True)
    shape = [count for count, _ in groups]
    if straight and flush:
        value = 8
    elif flush:
        value = 5
    elif straight:
        value = 4
    else:
        value = {(4, 1): 7, (3, 2): 6, (3, 1): 3, (2, 2): 2, (2, 1): 1}.get(tuple(shape[:2]), 0)
    return value, [rank for _, rank in groups]


class Table:
    """The cards of a game, which nobody but this program knows."""

    def __init__(self, players: list[str]) -> None:
        self.players = players
        self.deck: list[str] = []
        self.board: list[str] = []
        self.cards: dict[str, list[str]] = {}

    def new_hand(self) -> str:
        """Shuffle, and deal two cards to everybody. Only their owners see them."""
        self.deck = [rank + suit for rank in RANKS for suit in SUITS]
        random.shuffle(self.deck)
        self.board = []
        self.cards = {name: [self.deck.pop(), self.deck.pop()] for name in self.players}
        return "Everybody has two cards."

    def my_cards(self, context: kerness.ToolContext) -> dict[str, list[str]]:
        """Look at your own two cards, and at those on the table."""
        return {"yours": self.cards.get(context.actor, []), "table": self.board}

    def next_cards(self) -> list[str]:
        """Turn over the flop, then the turn, then the river. Gives all that are open."""
        if not self.cards or len(self.board) == 5:
            raise ValueError("There is nothing to turn over. Start with new_hand.")
        self.board += [self.deck.pop() for _ in range(1 if self.board else 3)]
        return self.board

    def showdown(self, players: list[str]) -> dict[str, object]:
        """Show the cards of the players who are still in, and say whose hand is best.

        Args:
            players: The names of all who have not folded.
        """
        strangers = [name for name in players if name not in self.cards]
        if strangers or not players:
            raise ValueError(f"In this hand are {', '.join(self.cards) or 'no players yet'}.")
        if len(self.board) < 5:
            raise ValueError("Turn over all five cards first, with next_cards.")
        best = {
            name: max(strength(five) for five in combinations(self.cards[name] + self.board, 5))
            for name in players
        }
        top = max(best.values())
        return {
            "cards": {name: self.cards[name] for name in players},
            "hands": {name: BEATS[value] for name, (value, _) in best.items()},
            "winners": [name for name in players if best[name] == top],
        }


def main() -> None:
    session = kerness.Session(str(Path(__file__).with_name("texas_holdem.md")), memory=None)
    table = Table([agent.name for agent in session.team if agent.role != "orchestrator"])
    for tool in (table.new_hand, table.my_cards, table.next_cards, table.showdown):
        session.tool(tool)

    result = session.run()

    print("\n--- Result ---")
    print("Winner:", result.fields["winner"])
    print(json.dumps(result.fields["hands"], ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
