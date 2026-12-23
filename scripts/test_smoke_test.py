import json
import unittest

try:
    from scripts import smoke_test
except ImportError:
    import smoke_test


def event(event_type, **fields):
    return {"type": event_type, **fields}


def response(text, status="completed"):
    return {
        "object": "response",
        "status": status,
        "output": [
            {
                "type": "message",
                "content": [{"type": "output_text", "text": text}],
            }
        ],
    }


def stream_events(delta_text="5", terminal_text="5", status="completed", event_type="response.completed"):
    return [
        event("response.output_text.delta", delta=delta_text),
        event(event_type, response=response(terminal_text, status)),
    ]


class ResponsesStreamTest(unittest.TestCase):
    def test_trailing_done_is_ignored(self):
        class FakeResponse:
            def events(self):
                return [json.dumps(item) for item in stream_events()] + ["[DONE]"]

        events = smoke_test.responses_events(FakeResponse())
        self.assertEqual(len(events), 2)
        smoke_test.validate_responses_stream(events)

    def test_terminal_output_must_match_deltas(self):
        events = stream_events(delta_text="5 but different")
        with self.assertRaisesRegex(AssertionError, "terminal output and deltas disagree"):
            smoke_test.validate_responses_stream(events)

    def test_incomplete_stream_requires_expected_answer(self):
        events = stream_events(
            delta_text="",
            terminal_text="",
            status="incomplete",
            event_type="response.incomplete",
        )
        with self.assertRaisesRegex(AssertionError, "unexpected answer"):
            smoke_test.validate_responses_stream(events)

    def test_terminal_status_must_match_event(self):
        events = stream_events(status="incomplete")
        with self.assertRaisesRegex(AssertionError, "status disagree"):
            smoke_test.validate_responses_stream(events)


if __name__ == "__main__":
    unittest.main()
