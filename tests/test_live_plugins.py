"""Offline regression tests for the opt-in plugin acceptance checks."""

import contextlib
import io
import unittest
from unittest.mock import patch

import live_plugins as live


URL = 'https://pan.baidu.com/s/demo?pwd=test'
MAGNETS = ['magnet:?xt=urn:btih:' + c * 40 for c in 'abc']


def page(urls=(URL,), state='succeeded', pending=0, generation=1, source='plugin:demo'):
    kind = 'magnet' if urls and urls[0].startswith('magnet:') else 'baidu'
    links = [dict(type=kind, url=u, password='test' if kind == 'baidu' else '') for u in urls]
    return dict(data=dict(
        sources=dict(plugin=dict(state=state, pending=pending, generation=generation)),
        results=[dict(title='Demo film', unique_id='demo-1', links=links)] if urls else [],
        merged_by_type={kind: [dict(url=l['url'], password=l['password'], source=source) for l in links]},
    ))


def checked(url, validity='valid', activity=None):
    return dict(url=url, disk_type='magnet' if url.startswith('magnet:') else 'baidu',
                validity=dict(status=validity), activity=dict(status=activity))


class LivePluginTest(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.output = stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
        self.post = stack.enter_context(patch.object(live, 'post'))

    def test_only_complete_source_with_a_valid_link_passes(self):
        for state, pending, validity, expected in [
            ('succeeded', 0, 'valid', 'PASS'), ('cached', 0, 'valid', 'PASS'),
            ('partial', 0, 'valid', 'FAIL'), ('succeeded', 1, 'valid', 'FAIL'),
            ('failed', 0, 'valid', 'FAIL'), ('succeeded', 0, 'unknown', 'FAIL'),
            ('succeeded', 0, 'invalid', 'FAIL'),
        ]:
            with self.subTest(state=state, pending=pending, validity=validity):
                self.post.side_effect = [page(state=state, pending=pending),
                                         dict(results=[checked(URL, validity)])]
                self.assertEqual(live.verify(0, 'demo', 'demo', 4), expected)
        self.assertNotIn(URL, self.output.getvalue())

    def test_empty_unrelated_or_wrong_source_never_checks_links(self):
        for data, query in [(page([]), 'demo'), (page(), 'other'),
                            (page(source='plugin:other'), 'demo')]:
            self.post.side_effect = [data]
            self.assertEqual(live.verify(0, 'demo', query, 4), 'FAIL')

    def test_incorrect_code_and_mismatched_checks_are_rejected(self):
        data = page()
        data['data']['results'][0]['links'][0]['password'] = ''
        data['data']['merged_by_type']['baidu'][0]['password'] = ''
        for replies in [[data], [page(), dict(results=[])],
                        [page(), dict(results=[checked(URL + 'other')])]]:
            self.post.side_effect = replies
            with self.assertRaises(live.VerificationError):
                live.verify(0, 'demo', 'demo', 4)

    def test_combined_credits_only_matching_rows_and_checks_shared_links_once(self):
        for changes, expected in [({}, 'PASS'), ({'title':'other'}, 'FAIL'),
                                  ({'unique_id':'more-1'}, 'FAIL'), ({'channel':'other'}, 'FAIL'),
                                  ({'links':[dict(type='baidu', url=URL, password='wrong')]}, 'FAIL')]:
            data = page()
            row = dict(data['data']['results'][0], unique_id='second-1')
            row.update(changes)
            data['data']['results'].append(row)
            self.post.side_effect = [data, dict(results=[checked(URL)])]
            self.assertEqual(live.verify_combined(0, ['demo', 'second'], 'Demo', 4), expected)
            self.assertEqual(self.post.call_args_list[-2].args[2]['plugins'], ['demo', 'second'])
            self.assertEqual(len(self.post.call_args.args[2]['items']), 1)
        self.assertNotIn(URL, self.output.getvalue())

    def test_combined_rejects_partial_and_unattributed_winners(self):
        self.post.side_effect = [page(state='partial')]
        with self.assertRaises(live.VerificationError):
            live.verify_combined(0, ['demo', 'second'], 'Demo', 4)
        self.post.side_effect = [page(source='plugin:second')]
        self.assertEqual(live.verify_combined(0, ['demo', 'second'], 'Demo', 4), 'FAIL')
        self.assertEqual(self.post.call_count, 2)

    @patch.object(live.time, 'sleep')
    def test_polling_never_accepts_another_batch(self, sleep):
        self.post.side_effect = [page(state='running', pending=1), page(generation=2)]
        with self.assertRaisesRegex(live.VerificationError, 'generation changed'):
            live.search(0, 'demo', 'demo')
        sleep.assert_called_once()

    @patch.object(live.time, 'monotonic', side_effect=[0, 9.9])
    def test_no_new_request_after_deadline(self, clock):
        self.post.return_value = page(state='running', pending=1)
        with self.assertRaisesRegex(live.VerificationError, 'incomplete'):
            live.search(0, 'demo', 'demo')
        self.post.assert_called_once()

    def test_magnet_checks_require_same_complete_merged_view(self):
        for view in [page(MAGNETS, generation=2), page(MAGNETS, state='partial'),
                     page(MAGNETS, source='plugin:other'), page(MAGNETS[:-1])]:
            self.post.side_effect = [page(MAGNETS), view]
            with self.assertRaises(live.VerificationError):
                live.verify(0, 'demo', 'demo', 3, True)

    def test_mixed_status_plans_are_forwarded_in_order(self):
        a, b = [dict(revision=i, route='public', targets=[dict(id=str(i))]) for i in (1, 2)]
        statuses = [dict(activity_plan=a), dict(status='unknown', activity=dict(status='peers_only')),
                    dict(activity_plan=b)]
        checks = [checked(MAGNETS[0], 'unknown', 'none_reported'), checked(MAGNETS[2], 'valid', 'seeded')]
        self.post.side_effect = [page(MAGNETS), page(MAGNETS, state='cached'),
                                 dict(results=statuses), dict(results=checks)]
        self.assertEqual(live.verify(0, 'demo', 'demo', 3, True), 'PASS')
        _, merge, status, links = [call.args for call in self.post.call_args_list]
        self.assertEqual((merge[2]['res'], merge[2]['validity']), ('merge', 'valid_or_unknown'))
        self.assertEqual((status[1], links[1]), ('/api/check/status', '/api/check/links'))
        self.assertEqual(links[2]['items'], [dict(status[2]['items'][i], activity_plan=plan)
                                            for i, plan in [(0, a), (2, b)]])
        self.assertIn('valid=1 invalid=0 unknown=2', self.output.getvalue())
        self.assertNotIn('btih:', self.output.getvalue())

    def test_magnet_format_or_inconclusive_activity_cannot_pass(self):
        self.post.side_effect = [page(MAGNETS)]
        self.assertEqual(live.verify(0, 'demo', 'demo', 3), 'MAGNET_FORMAT_ONLY')
        statuses = [dict(status='unknown', activity=dict(status=state))
                    for state in ['seeded', 'peers_only', 'none_reported']]
        self.post.side_effect = [page(MAGNETS), page(MAGNETS), dict(results=statuses)]
        self.assertEqual(live.verify(0, 'demo', 'demo', 3, True), 'FAIL')
        self.assertIn('valid=0 invalid=0 unknown=3', self.output.getvalue())


if __name__ == '__main__':
    unittest.main()
