import unittest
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
