"""Live output, for a provider written in Python.

``Session.start(delta_sink=...)`` hears what an agent writes while it writes it.
The built-in providers stream on their own whenever somebody is listening. A
:class:`~kerness.provider.Provider` subclass joins in by calling :func:`emit`
with each piece as it arrives, and still returns the whole reply from ``chat``::

    def chat(self, model, messages):
        text = ""
        for piece in self.client.stream(model, messages):
            if stream.stopped():
                raise KernessError("cancelled")
            stream.emit(piece)
            text += piece
        return ProviderResponse(content=text)

What is emitted is a preview. The reply that counts is the one returned. The run
can be cancelled while it is written, and :func:`stopped` says when that happened.
"""

from kerness._core import (
    stream_discard as discard,
    stream_emit as emit,
    stream_listening as listening,
    stream_stopped as stopped,
)

__all__ = ["discard", "emit", "listening", "stopped"]
