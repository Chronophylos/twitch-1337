import unittest
from unittest.mock import patch
from urllib.error import HTTPError

from candidate import evidence, release


class CandidateTests(unittest.TestCase):
    def test_rejects_incomplete_evidence(self):
        provenance = {'SLSA': {'buildDefinition': {'internalParameters': {
            'buildConfig': {'llbDefinition': []},
        }}}}
        with self.assertRaisesRegex(ValueError, 'provenance'):
            evidence({}, provenance)
        provenance['SLSA']['buildDefinition']['internalParameters']['buildConfig']['llbDefinition'] = [{}]
        with self.assertRaisesRegex(ValueError, 'Rust package'):
            evidence({'SPDX': {'packages': [{'name': 'twitch-1337'}]}}, provenance)

    def test_retry_does_not_overwrite_a_release(self):
        class Tags(dict):
            def manifest(self, ref):
                return self[ref], {}

        tags = Tags({'candidate-12-1': 'first', 'b9.1': 'first', 'latest': 'previous'})
        args = tags, 'example.invalid/image', 'first', 'candidate-12-1', 'b9.1'
        release(*args)
        self.assertEqual(tags['latest'], 'previous')
        tags['b9.1'] = 'different'
        with self.assertRaisesRegex(ValueError, 'another digest'):
            release(*args)
        tags['candidate-12-1'] = 'moved'
        with self.assertRaisesRegex(ValueError, 'Candidate digest changed'):
            release(*args)
        with self.assertRaisesRegex(ValueError, 'identity'):
            release(*args[:-1], 'latest')

    def test_registry_failure_is_not_a_free_tag(self):
        class Unavailable:
            def manifest(self, ref):
                if ref == 'b9.1':
                    raise HTTPError(ref, 503, 'unavailable', {}, None)
                return 'first', {}

        with self.assertRaises(HTTPError) as error:
            release(Unavailable(), 'example.invalid/image', 'first', 'candidate-12-1', 'b9.1')
        self.assertEqual(error.exception.code, 503)
        error.exception.close()

    @patch('time.sleep')
    @patch('candidate.subprocess.run')
    def test_new_tag_may_take_a_moment_to_read_back(self, push, sleep):
        class Lagging:
            def __init__(self, *answers):
                self.answers = list(answers)

            def manifest(self, ref):
                if ref != 'b9.1':
                    return 'first', {}
                answer = self.answers.pop(0) if len(self.answers) > 1 else self.answers[0]
                if isinstance(answer, int):
                    raise HTTPError(ref, answer, 'lagging', {}, None)
                return answer, {}

        args = 'example.invalid/image', 'first', 'candidate-12-1', 'b9.1'
        release(Lagging(404, 404, 503, 'first'), *args)
        push.assert_called_once()
        for never in (404, 'different'):
            with self.subTest(never=never), self.assertRaisesRegex(ValueError, 'does not read back'):
                release(Lagging(404, never), *args)
