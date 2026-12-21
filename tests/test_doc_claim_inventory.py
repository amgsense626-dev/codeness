from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from scripts import tracked_doc_inventory as inventory


class SemanticInventoryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.write('README.md', 'A declaration without keywords.\nYou must run the checker.\n')
        data = (self.root / 'README.md').read_bytes()
        self.write('SOURCE-MANIFEST.json', json.dumps({
            'schema_version': 1, 'files': {'README.md': hashlib.sha256(data).hexdigest()}}))
        self.tracked = {'README.md', 'SOURCE-MANIFEST.json'}

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding='utf-8')
        return path

    def result(self, **kwargs):
        return inventory.inventory(self.root, self.tracked, 'working-tree', **kwargs)

    def review(self, **changes):
        row = {'path': 'README.md',
               'source_sha256': hashlib.sha256((self.root / 'README.md').read_bytes()).hexdigest(),
               'review_status': 'partial',
               'claims': [{'line': 2, 'end_line': 2, 'claim': 'You must run the checker.',
                           'source_excerpt': 'You must run the checker.',
                           'category': 'mechanically_enforceable', 'evidence': [],
                           'recommendation': 'Enforce the checker in CI.'}]}
        row.update(changes)
        return self.write('review.json', json.dumps({'schema_version': 1, 'reviewer': 'test', 'files': [row]}))

    def test_index_keeps_every_nonempty_line_and_reports_pending_coverage(self):
        self.write('README.md', '\nA declaration without keywords.\n\nYou must run the checker.\n')
        report = inventory.semantic_claim_inventory(self.root, self.result(), [])
        self.assertEqual([unit['line'] for unit in report['files'][0]['review_units']], [2, 4])
        self.assertEqual(report['summary']['unreviewed_file_count'], 1)
        self.assertFalse(report['summary']['semantic_review_complete'])
        self.assertEqual(report['summary']['claim_count'], 0)

    def test_index_has_no_heuristic_candidate_limit(self):
        lines = [f'Declaration {index}.' for index in range(inventory.CLAIM_LIMIT + 1)]
        self.write('README.md', '\n'.join(lines))
        report = inventory.semantic_claim_inventory(self.root, self.result(), [])
        units = report['files'][0]['review_units']
        self.assertEqual(len(units), len(lines))
        self.assertEqual(units[-1]['text'], lines[-1])

    def test_source_and_line_hashes_use_utf8_bytes(self):
        text = '提示 must remain visible.'
        self.write('README.md', text + '\n')
        report = inventory.semantic_claim_inventory(self.root, self.result(), [])
        row = report['files'][0]
        source_bytes = (self.root / 'README.md').read_bytes()
        self.assertEqual(row['source_sha256'], hashlib.sha256(source_bytes).hexdigest())
        self.assertEqual(row['review_units'][0]['text_sha256'], hashlib.sha256(text.encode('utf-8')).hexdigest())
        self.assertGreater(row['bytes'], len(text) + 1)
        self.assertTrue(row['utf8_decode_valid'])

    def test_bom_unicode_sources_index_and_import_with_raw_byte_hash(self):
        text = 'A Unicode declaration \u63d0\u793a.\nYou must run the checker.\n'
        cases = (
            ('utf-8-sig', text.encode('utf-8-sig'), True),
            ('utf-16', text.encode('utf-16'), False),
            ('utf-16', b'\xfe\xff' + text.encode('utf-16-be'), False),
            ('utf-32', text.encode('utf-32'), False),
            ('utf-32', b'\x00\x00\xfe\xff' + text.encode('utf-32-be'), False),
        )
        for encoding, data, valid_utf8 in cases:
            with self.subTest(encoding=encoding, bom=data[:4].hex()):
                (self.root / 'README.md').write_bytes(data)
                report = inventory.semantic_claim_inventory(self.root, self.result(), [self.review()])
                row = report['files'][0]
                self.assertEqual(row['source_sha256'], hashlib.sha256(data).hexdigest())
                self.assertEqual(row['text_encoding'], encoding)
                self.assertTrue(row['text_decode_valid'])
                self.assertEqual(row['utf8_decode_valid'], valid_utf8)
                self.assertEqual([unit['text'] for unit in row['review_units']], text.splitlines())
                self.assertEqual(row['claims'][0]['line'], 2)

    def test_malformed_bom_unicode_reviews_are_rejected(self):
        (self.root / 'README.md').write_bytes(b'\xff\xfe\x00')
        row = inventory.semantic_claim_inventory(self.root, self.result(), [])['files'][0]
        self.assertEqual(row['text_encoding'], 'utf-16')
        self.assertFalse(row['text_decode_valid'])
        with self.assertRaisesRegex(ValueError, 'source text cannot be decoded'):
            inventory.semantic_claim_inventory(self.root, self.result(), [self.review()])

    def test_review_scope_and_exact_content_provenance_are_preserved(self):
        provenance = {'method': 'identical_source_bytes', 'reviewed_path': 'docs/original.md'}
        review = self.review(review_scope='historical_capture', source_role='terminal_fixture',
                             role_evidence=['tests/capture.py writes this fixture'],
                             review_provenance=provenance)
        row = inventory.semantic_claim_inventory(self.root, self.result(), [review])['files'][0]
        self.assertEqual(row['review_scope'], 'historical_capture')
        self.assertEqual(row['source_role'], 'terminal_fixture')
        self.assertEqual(row['role_evidence'], ['tests/capture.py writes this fixture'])
        self.assertEqual(row['review_provenance'], provenance)

    def test_partial_and_complete_reviews_have_distinct_coverage(self):
        partial = inventory.semantic_claim_inventory(self.root, self.result(), [self.review()])
        self.assertEqual(partial['summary']['partial_file_count'], 1)
        self.assertFalse(partial['summary']['semantic_review_complete'])
        complete_review = self.review(review_status='complete')
        data = json.loads(complete_review.read_text())
        data['files'][0]['non_claims'] = [{
            'line': 1, 'end_line': 1, 'reason': 'Standalone declaration, not a claim.'}]
        complete_review.write_text(json.dumps(data))
        complete = inventory.semantic_claim_inventory(self.root, self.result(), [complete_review])
        self.assertEqual(complete['summary']['complete_file_count'], 1)
        self.assertTrue(complete['summary']['semantic_review_complete'])
        self.assertEqual(complete['summary']['claims_by_category']['mechanically_enforceable'], 1)
        self.assertEqual(complete['files'][0]['coverage_status'], 'complete')
        self.assertEqual(complete['files'][0]['unclassified_lines'], [])

    def test_complete_attestation_with_unclassified_line_is_not_complete(self):
        review = self.review(review_status='complete')
        report = inventory.semantic_claim_inventory(self.root, self.result(), [review])
        row = report['files'][0]
        self.assertEqual(row['declared_review_status'], 'complete')
        self.assertEqual(row['review_status'], 'incomplete_coverage')
        self.assertEqual(row['coverage_status'], 'incomplete')
        self.assertEqual(row['unclassified_lines'], [1])
        self.assertEqual(report['summary']['complete_file_count'], 0)
        self.assertEqual(report['summary']['incomplete_coverage_file_count'], 1)
        self.assertFalse(report['summary']['semantic_review_complete'])

    def test_empty_prose_is_reported_as_vacuous_and_empty_inventory_is_not_complete(self):
        for content in ('', ' \t\n  \r\n'):
            with self.subTest(content=repr(content)):
                self.write('README.md', content)
                data = (self.root / 'README.md').read_bytes()
                review_path = self.write('empty-review.json', json.dumps({
                    'schema_version': 1,
                    'reviewer': 'test',
                    'files': [{
                        'path': 'README.md',
                        'source_sha256': hashlib.sha256(data).hexdigest(),
                        'review_status': 'complete',
                        'claims': [],
                        'non_claims': [],
                    }],
                }))
                report = inventory.semantic_claim_inventory(self.root, self.result(), [review_path])
                self.assertEqual(report['files'][0]['coverage_status'], 'complete_empty')
                self.assertEqual(report['summary']['empty_reviewed_file_count'], 1)
                self.assertTrue(report['summary']['semantic_review_complete'])

        empty_inventory = inventory.semantic_claim_inventory(
            self.root,
            {'inventory_scope': 'working-tree', 'prose_or_template_files': [],
             'embedded_agent_prompt_sources': []},
            [],
        )
        self.assertFalse(empty_inventory['summary']['semantic_review_complete'])

    def test_non_claim_ranges_cannot_overlap_claim_ranges(self):
        review = self.review()
        data = json.loads(review.read_text())
        data['files'][0]['non_claims'] = [{
            'line': 2, 'end_line': 2, 'reason': 'This is not a claim.'}]
        review.write_text(json.dumps(data))
        with self.assertRaisesRegex(ValueError, 'overlapping claim and non-claim coverage'):
            inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_stale_reviews_are_rejected(self):
        review = self.review()
        self.write('README.md', 'Changed after review.\n')
        with self.assertRaisesRegex(ValueError, 'stale claim review source hash'):
            inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_duplicate_file_reviews_are_rejected(self):
        review = self.review()
        with self.assertRaisesRegex(ValueError, 'duplicate file review'):
            inventory.semantic_claim_inventory(self.root, self.result(), [review, review])

    def test_source_changes_during_review_loading_are_rejected(self):
        review = self.review()
        load = inventory.load_claim_reviews

        def change_source_after_loading(root, paths):
            reviews = load(root, paths)
            self.write('README.md', 'Changed during inventory.\n')
            return reviews

        with mock.patch.object(inventory, 'load_claim_reviews', side_effect=change_source_after_loading):
            with self.assertRaisesRegex(ValueError, 'source changed during inventory'):
                inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_unreviewed_source_changes_after_metadata_scan_are_rejected(self):
        result = self.result()
        self.write('README.md', 'Changed after metadata collection.\n')
        with self.assertRaisesRegex(ValueError, 'source changed during inventory'):
            inventory.semantic_claim_inventory(self.root, result, [])

    def test_invalid_categories_ranges_and_evidence_are_rejected(self):
        for change in ({'category': 'mixed'}, {'line': True}, {'end_line': 4}, {'evidence': [1]}):
            review = self.review()
            data = json.loads(review.read_text())
            data['files'][0]['claims'][0].update(change)
            review.write_text(json.dumps(data))
            with self.subTest(change=change), self.assertRaises(ValueError):
                inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_duplicate_claims_are_rejected(self):
        review = self.review()
        data = json.loads(review.read_text())
        data['files'][0]['claims'] *= 2
        review.write_text(json.dumps(data))
        with self.assertRaisesRegex(ValueError, 'duplicate claim'):
            inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_distinct_claims_cannot_overlap_source_lines(self):
        review = self.review()
        data = json.loads(review.read_text())
        data['files'][0]['claims'].append({
            'line': 2, 'end_line': 2,
            'claim': 'The checker is mandatory.',
            'source_excerpt': 'You must run the checker.',
            'category': 'judgment', 'evidence': [],
            'recommendation': 'Retain concise guidance.'})
        review.write_text(json.dumps(data))
        with self.assertRaisesRegex(ValueError, 'overlapping claim coverage'):
            inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_claim_source_excerpt_must_match_reviewed_lines(self):
        review = self.review()
        data = json.loads(review.read_text())
        data['files'][0]['claims'][0]['source_excerpt'] = 'A declaration without keywords.'
        review.write_text(json.dumps(data))
        with self.assertRaisesRegex(ValueError, 'source excerpt does not match'):
            inventory.semantic_claim_inventory(self.root, self.result(), [review])

    def test_invalid_utf8_is_indexed_with_explicit_encoding_status(self):
        (self.root / 'README.md').write_bytes(b'bad utf8 \xff\n')
        report = inventory.semantic_claim_inventory(self.root, self.result(), [])
        self.assertFalse(report['files'][0]['utf8_decode_valid'])
        self.assertEqual(report['files'][0]['review_status'], 'unreviewed')

    def test_repository_scope_finds_additional_docs_rules_and_archives(self):
        for name in ('nested/design.md', 'nested/guide.mdx', 'architecture/overview.adoc',
                     'LICENSE', '.cursor/rules/core.mdc', '.cursorrules', '.iteration/run/report.md'):
            self.write(name, 'Read this source.\n')
        scoped = inventory.inventory(self.root, self.tracked, 'working-tree')
        broad = inventory.inventory(self.root, self.tracked, 'repository')
        archived = inventory.inventory(self.root, self.tracked, 'repository', include_archives=True)
        scoped_names = {row['path'] for row in scoped['prose_or_template_files']}
        broad_names = {row['path'] for row in broad['prose_or_template_files']}
        archive_names = {row['path'] for row in archived['prose_or_template_files']}
        self.assertNotIn('nested/design.md', scoped_names)
        self.assertIn('nested/design.md', broad_names)
        self.assertIn('nested/guide.mdx', broad_names)
        self.assertIn('architecture/overview.adoc', broad_names)
        self.assertIn('LICENSE', broad_names)
        self.assertIn('.cursor/rules/core.mdc', scoped_names)
        self.assertIn('.cursorrules', scoped_names)
        self.assertNotIn('.iteration/run/report.md', broad_names)
        self.assertIn('.iteration/run/report.md', archive_names)

    def test_structured_prompt_assets_require_field_review(self):
        self.write('rust/prompts/catalog.json', '{"prompt":"Must check this"}\n')
        report = inventory.semantic_claim_inventory(self.root, self.result(), [])
        row = next(row for row in report['files'] if row['path'].endswith('catalog.json'))
        self.assertEqual(row['review_units'], [])
        self.assertEqual(row['review_unit_scope'], 'requires_symbol_or_field_review')
        self.assertEqual(row['review_status'], 'unreviewed')

    def test_agent_facing_structured_state_requires_field_review(self):
        self.write('.agents/state/current.json', '{"objective":"Run the registered checks"}\n')
        result = self.result()
        metadata = next(row for row in result['prose_or_template_files']
                        if row['path'] == '.agents/state/current.json')
        self.assertTrue(metadata['agent_facing'])
        self.assertEqual(metadata['semantic_review_status'], 'unreviewed')
        report = inventory.semantic_claim_inventory(self.root, result, [])
        row = next(row for row in report['files'] if row['path'] == metadata['path'])
        self.assertEqual(row['source_kind'], 'template_or_config')
        self.assertEqual(row['review_unit_scope'], 'requires_symbol_or_field_review')
        self.assertEqual(row['review_status'], 'unreviewed')

    def test_git_status_handles_rename_source_paths(self):
        (self.root / '.git').mkdir()
        raw = b'R  renamed.md\0old.md\0?? new.md\0 M README.md\0'
        with mock.patch.object(inventory.subprocess, 'check_output', side_effect=[b'a' * 40 + b'\n', raw]):
            snapshot, statuses = inventory.git_snapshot(self.root)
        self.assertEqual(snapshot['status_entry_count'], 3)
        self.assertNotIn('old.md', statuses)
        self.assertEqual(statuses['renamed.md'], 'R ')
        self.assertEqual(statuses['README.md'], ' M')


if __name__ == '__main__':
    unittest.main(verbosity=2)
