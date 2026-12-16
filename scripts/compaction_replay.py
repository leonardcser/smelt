"""Offline growth forecast and compaction sensitivity study. Python 3.10+, no deps.

Run: python3 scripts/compaction_replay.py [path/to/smelt.db]
Only reads numeric request metadata and adjacent logs/*.jsonl compaction events.
Historical cutoffs are fixed; this is not a benchmark on future production data.
"""

import json
import math
import sqlite3
import sys
from bisect import bisect_right
from collections import defaultdict
from pathlib import Path
from statistics import mean

ASTRA = 'gpt-6.3-astra'
# model, split time, observation end (exclusive), forecast horizon in ms
STUDIES = [(ASTRA, 1797076000000, 1797101400000, 210000),
           ('gpt-6.2-sol', 1795879000000, 1797000000000, 60000)]
LIMIT = 217600


def quantile(values, p):
    return sorted(values)[math.ceil(p * len(values)) - 1]


def segments(rows, model, end):
    # In the study windows, started_at holds the response time, not the send time.
    # Never use output/context for a request until the response is recorded.
    times, counts = [], []
    for t, m, n in rows:
        if t >= end:
            break
        if times and (m != model or n < counts[-1] - 2000):
            yield times, counts, t
            times, counts = [], []
        if m == model:
            times.append(t)
            counts.append(n)
    if times:
        yield times, counts, end


def recent(times, counts, i, h):
    j = max(0, bisect_right(times, times[i] - h, 0, i + 1) - 1)
    return max(0, counts[i] - counts[j])


def examples(rows, model, end, h):
    # Non-overlapping target intervals. Keep idle time (including zero growth).
    # A reset/switch before the target matures censors the example.
    for times, counts, stop in segments(rows, model, end):
        next_due = times[0] + h
        for i, t in enumerate(times):
            if t < next_due or counts[i] < 40000:
                continue
            if t + h >= stop:
                break
            j = bisect_right(times, t + h) - 1
            yield t, recent(times, counts, i, h), max(0, counts[j] - counts[i])
            next_due = t + h


def fit(train, p):
    # Predict growth over the next horizon. All residual calibration, state
    # boundaries and conditional distributions come from the training set.
    x, y = zip(*train)
    cuts = [quantile(x, q) for q in (1/3, 2/3)]
    states = defaultdict(list)
    for a, b in train:
        states[bisect_right(cuts, a)].append(b)
    global_q = quantile(y, p)
    conditional = {s: quantile(v, p) for s, v in states.items()}
    models = {'pooled': lambda _: global_q,
              '3-state': lambda a: conditional.get(bisect_right(cuts, a), global_q)}
    for name, weight in [('recent', 1), ('blend20', .2)]:
        offset = quantile([b - weight*a for a, b in train], p)
        models[name] = lambda a, w=weight, k=offset: max(0, w*a + k)
    return models


def score(test, models, p):
    # Give each session equal weight. Quantile loss penalizes a token of
    # underprediction 9x as much as overprediction at p=.90.
    baseline = {}
    for name, predict in models.items():
        losses, covered, sizes = {}, [], []
        for sid, pairs in test.items():
            errors = [b - predict(a) for a, b in pairs]
            losses[sid] = mean(max(p*e, (p-1)*e) for e in errors)
            covered.append(mean(e <= 0 for e in errors))
            sizes.append(mean(predict(a) for a, _ in pairs))
        if name == 'pooled':
            baseline = losses
        diff = [losses[s] - baseline[s] for s in test]
        loo = [mean(diff[:i] + diff[i+1:]) for i in range(len(diff))]
        print(f'{name:8} q={p:.2f} loss={mean(losses.values()):6.0f} '
              f'coverage={mean(covered):5.1%} avg={mean(sizes):6.0f} '
              f'leave-one-session-out loss delta [{min(loo):.0f}, {max(loo):.0f}]')


def events(folder, start, end):
    # Only completed triplets within one process, with matching trigger size.
    for path in sorted(folder.glob('*.jsonl')):
        launch = trigger = None
        for line in path.open():
            if '"event":"compaction"' not in line[:160]:
                continue
            event = json.loads(line)
            t, data = event['ts'], event['data']
            if not start <= t < end:
                continue
            phase = data['phase']
            if phase == 'ahead-start':
                launch, trigger = t, None
            elif phase == 'trigger-pre-request':
                trigger = t, data['before_tokens']
            elif phase == 'summarize-ahead' and launch and trigger:
                if trigger[1] == data['before_tokens'] and launch <= trigger[0] <= t:
                    yield launch, trigger[0], t
                launch = trigger = None
            elif phase in ('ahead-discarded', 'ahead-failed', 'summarize-pre-request'):
                launch = trigger = None


def replay(db, folder, sessions, split, end, h, models, median_pace):
    # Use real trigger-to-install wait as the outcome. No counterfactual
    # policy may start later than 25k. Move launch earlier by the difference
    # between two simulated crossings, not the absolute gap to the log event.
    # This approximates pre-request decisions with *completed* response counts.
    asks = list(db.execute('''select sid, 2*started_at-completed_at, started_at
        from requests where kind='engine_ask' and model=? and started_at<?
        and output_tokens>1000 and completed_at>started_at''', (ASTRA, end)))
    policies = {str(k): (lambda _, k=k: k) for k in [25000, 35000, 40000, 45000]}
    policies.update(models)
    # Exploratory sensitivity: center each dynamic policy on 40k at the
    # training median pace instead of comparing very different lead budgets.
    for name, model in models.items():
        if name != 'pooled':
            policies[name+'@40'] = lambda x, f=model: 40000 + f(x) - f(median_pace)
    scores = defaultdict(list)
    total = 0
    for launch, trigger, install in events(folder, split, end):
        total += 1
        matched = [(s, finish) for s, t, finish in asks if abs(t-launch) <= 2000]
        if len(matched) != 1:
            continue
        sid, finish = matched[0]
        if sid not in sessions or sessions[sid][0][0] < split or finish > install+2000:
            continue
        runs = list(segments(sessions[sid], ASTRA, launch+1))
        if not runs or runs[-1][2] != launch+1:
            continue
        times, counts, _ = runs[-1]
        if counts[0] >= LIMIT - LIMIT/4:
            continue
        # The actual launch is always an available fallback, even when a tool
        # result not yet reflected in the audit counts caused the crossing.
        first = {}
        for i, t in enumerate(times):
            x = recent(times, counts, i, h)
            for name, predict in policies.items():
                lead = min(LIMIT/4, max(25000, predict(x)))
                if counts[i] >= LIMIT - lead:
                    first.setdefault(name, i)
        anchor = first.get('25000', len(times))
        times.append(launch)
        counts.append(LIMIT-25000)
        for name in policies:
            i = first.get(name, anchor)
            assert i <= anchor
            gain = times[anchor] - times[i]
            wait = (install-trigger)/1000
            extra = max(0, counts[anchor]-counts[i])
            scores[name].append((sid, max(0, wait-gain/1000), extra,
                                 max(0, wait-gain/2000)))
    print(f'Astra paired replay: {len(scores["25000"])}/{total} logged cycles, '
          f'{len(set(r[0] for r in scores["25000"]))} sessions')
    for name, rows in scores.items():
        _, waits, extra, half = zip(*rows)
        print(f'{name:8} waits>1s={sum(w>1 for w in waits):2} total={sum(waits):5.1f}s '
              f'worst={max(waits):5.1f}s mean extra={mean(extra):5.0f} '
              f'half-gain total={sum(half):5.1f}s')


def main(path):
    db = sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True)
    db.execute('begin')
    sessions = defaultdict(list)
    for sid, t, m, n in db.execute('''select sid, started_at, model, context_tokens
            from requests where kind='turn' and context_tokens>0
            and completed_at>started_at order by started_at, id'''):
        sessions[sid].append((t, m, n))
    for model, split, end, h in STUDIES:
        train, test = defaultdict(list), defaultdict(list)
        for sid, rows in sessions.items():
            early = rows[0][0] < split
            group = train if early else test
            for t, a, b in examples(rows, model, split if early else end, h):
                assert (t+h < split if early else split <= t and t+h < end)
                group[sid].append((a, b))
        assert train.keys().isdisjoint(test)
        pairs = [pair for batch in train.values() for pair in batch]
        print(f'{model} {h//1000}s train={len(pairs)}/{len(train)} sessions '
              f'test={sum(map(len, test.values()))}/{len(test)} sessions')
        for p in [.5, .9]:
            models = fit(pairs, p)
            score(test, models, p)
        if model == ASTRA:
            median_pace = quantile([a for a, _ in pairs], .5)
            replay(db, path.parent/'logs', sessions, split, end, h, models, median_pace)


if __name__ == '__main__':
    main(Path(sys.argv[1]) if len(sys.argv)>1 else Path.home()/'.local/state/smelt/smelt.db')
