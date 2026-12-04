import unittest

from assistant.llm import ModelClient, Reply
from assistant.search_qa import answer_question
from assistant.store import Chunk, ChunkStore, UserContext


class FakeClient(ModelClient):
    def complete(self, messages, max_tokens=1024):
        return Reply(text="Deploy by running make deploy.")


class SmokeTests(unittest.TestCase):
    def test_basic(self):
        store = ChunkStore([
            Chunk(
                "DOC-1",
                "c1",
                "Deploy Guide",
                "acme",
                frozenset(),
                "Run make deploy.",
                (0.1, 0.1, 1.0, 0.1),
            ),
        ])
        user = UserContext("u1", "acme", frozenset({"eng"}))
        out = answer_question(FakeClient(), store, user, "How do I deploy?")
        self.assertIsInstance(out["answered"], bool)
        self.assertIsInstance(out["answer"], str)
        self.assertIsInstance(out["sources"], list)
