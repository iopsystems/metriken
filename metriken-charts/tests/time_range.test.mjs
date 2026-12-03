import { afterEach, test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

// A chart whose spec carries `time_range` draws its time axis over that
// window, however little of it the data covers; without one the axis spans
// the data. The extent is read from the vendored ECharts, which computes it
// from the option the chart modules build.
globalThis.document = globalThis.document || {
    createElement() {},
    documentElement: { getAttribute: () => null },
    addEventListener() {},
    removeEventListener() {},
};
globalThis.getComputedStyle = globalThis.getComputedStyle || (() => ({ getPropertyValue: () => '' }));
globalThis.window = globalThis.window || { location: { search: '' } };

const echarts = createRequire(import.meta.url)('../assets/charts/echarts.min.js');
echarts.setPlatformAPI({ measureText: (text) => ({ width: text.length * 7 }) });
const { timeRangeMs, withTimeRange } = await import('../assets/charts/base.js');
const { Chart, ChartsState, axisExtentMs } = await import('../assets/charts/chart.js');
const { configureLineChart } = await import('../assets/charts/line.js');
const { configureMultiSeriesChart } = await import('../assets/charts/multi.js');
const { configureScatterChart } = await import('../assets/charts/scatter.js');
const { configureHeatmap } = await import('../assets/charts/heatmap.js');

const T0 = 1_700_000_000;
const rendered = [];
afterEach(() => {
    while (rendered.length) rendered.pop().dispose();
});

function configured(configure, spec) {
    const echart = echarts.init(null, null, { renderer: 'svg', ssr: true, width: 600, height: 300 });
    rendered.push(echart);
    const chart = new Chart({ spec, chartsState: new ChartsState(), interval: 1 });
    chart.echart = echart;
    chart.domNode = {
        classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
        style: {},
        querySelector: () => null,
        querySelectorAll: () => [],
        appendChild: () => {},
        addEventListener() {},
    };
    configure(chart);
    return chart;
}

const xExtent = (echart) => echart.getModel().getComponent('xAxis').axis.scale.getExtent();

// Sixty one-second rows starting 300 s into a 600 s window.
const times = Array.from({ length: 60 }, (_, i) => T0 + 300 + i);
const values = times.map(() => 1);
const WINDOW = [T0, T0 + 600];
const format = { unit_system: 'count' };

const lineSpec = (extra = {}) => ({
    opts: { id: 'c', title: 't', type: 'line', style: 'line', format },
    data: [times, values],
    ...extra,
});

for (const [name, configure, style] of [
    ['line', configureLineChart, 'line'],
    ['multi-series', configureMultiSeriesChart, 'multi'],
    ['percentile', configureScatterChart, 'scatter'],
]) {
    test(`a ${name} chart with a time_range draws the whole window`, () => {
        const chart = configured(configure, {
            ...lineSpec({ time_range: WINDOW }),
            opts: { id: 'c', title: 't', type: 'line', style, format },
            series_names: ['a'],
        });
        assert.deepEqual(xExtent(chart.echart), [WINDOW[0] * 1000, WINDOW[1] * 1000]);
    });

    test(`a ${name} chart without a time_range spans its data`, () => {
        const chart = configured(configure, {
            ...lineSpec(),
            opts: { id: 'c', title: 't', type: 'line', style, format },
            series_names: ['a'],
        });
        assert.deepEqual(xExtent(chart.echart), [times[0] * 1000, times[times.length - 1] * 1000]);
    });
}

// The heatmap draws its colour legend into the DOM after it sets the option;
// node has no DOM, so the legend draws into stubs.
const element = () => ({
    style: {},
    classList: { add() {}, remove() {} },
    getContext: () => ({ fillRect() {}, drawImage() {}, clearRect() {} }),
    appendChild() {},
    remove() {},
    querySelector: () => null,
    setAttribute() {},
});

test('a heatmap with a time_range draws the whole window', (t) => {
    t.mock.method(globalThis.document, 'createElement', element);
    const chart = configured(configureHeatmap, {
        opts: { id: 'h', title: 't', type: 'gauge', style: 'heatmap', format },
        time_data: times,
        data: times.map((_, i) => [i, 0, 1]),
        min_value: 0,
        max_value: 1,
        time_range: WINDOW,
    });
    assert.deepEqual(xExtent(chart.echart), [WINDOW[0] * 1000, WINDOW[1] * 1000]);
    // The last cell spans one sample, not the rest of the window: no cell
    // path carries a width in the 1e300 range.
    const svg = chart.echart.renderToSVGString();
    assert.ok(!/\de\+\d{2,}/.test(svg), 'a heatmap cell has a huge width');
});

test('a time_range that is not a finite, non-empty range is ignored', () => {
    for (const time_range of [undefined, null, [], [1], [2, 1], [1, 1], [NaN, 2], ['a', 'b'], 'x', [null, 5], [true, 5], ['', 5], [[], 5], ['1', '2']]) {
        assert.equal(timeRangeMs({ time_range }), null, JSON.stringify(time_range));
    }
    assert.deepEqual(timeRangeMs({ time_range: [1, 2] }), [1000, 2000]);
});

test('withTimeRange pins only time axes', () => {
    const option = { xAxis: [{ type: 'time', min: 'dataMin' }, { type: 'category' }] };
    const pinned = withTimeRange(option, { time_range: [1, 2] });
    assert.deepEqual(pinned.xAxis, [{ type: 'time', min: 1000, max: 2000 }, { type: 'category' }]);
    assert.equal(withTimeRange(option, {}), option);
});

test('the zoom extent is the time_range when set, else the data', () => {
    assert.deepEqual(axisExtentMs({ time_range: WINDOW }, times), [WINDOW[0] * 1000, WINDOW[1] * 1000]);
    assert.deepEqual(axisExtentMs({}, times), [times[0] * 1000, times[59] * 1000]);
    assert.equal(axisExtentMs({}, [T0]), null);
});

// The narrowest zoom is five samples whatever the window: echarts takes the
// dataZoom's minSpan as a percentage of the pinned axis, not of the data.
test('a chart with a time_range zooms to five samples', () => {
    const range = [T0, T0 + 3600];
    const chart = configured(configureLineChart, lineSpec({ time_range: range }));
    chart.echart.dispatchAction({
        type: 'dataZoom',
        startValue: (T0 + 310) * 1000,
        endValue: (T0 + 320) * 1000,
    });
    const dz = chart.echart.getOption().dataZoom[0];
    const span = 3600 * 1000;
    const visible = ((dz.end - dz.start) / 100) * span / 1000;
    assert.ok(Math.abs(visible - 10) < 0.01, `visible ${visible} s, minSpan ${dz.minSpan}`);
    assert.ok(Math.abs(dz.minSpan - (5 / 3600) * 100) < 1e-9, `minSpan ${dz.minSpan}`);
});

// A refetch over a longer window that returns the same data redraws the axis.
test('an update that changes only time_range moves the axis', () => {
    const chart = configured(configureLineChart, lineSpec({ time_range: WINDOW }));
    const later = [T0, T0 + 900];
    chart.update({ spec: lineSpec({ time_range: later }), interval: 1 });
    assert.deepEqual(xExtent(chart.echart), [later[0] * 1000, later[1] * 1000]);
});

// A zoom given in percentages is a fraction of the pinned window, so the
// rescaled y-axis covers the values in that part of the window.
test('a percentage zoom rescales y over the time_range', () => {
    const rising = times.map((_, i) => i);
    const chart = configured(configureLineChart, {
        opts: { id: 'c', title: 't', type: 'line', style: 'line', format },
        data: [times, rising],
        time_range: WINDOW,
    });
    // 50% to 55% of [T0, T0 + 600] is T0 + 300 to T0 + 330: rows 0 to 30.
    chart.chartsState.setZoom({ start: 50, end: 55 }, { source: 'local' });
    chart._rescaleYAxis();
    const y = chart.echart.getOption().yAxis[0];
    assert.deepEqual([y.min, y.max], [0 - 1.5, 30 + 1.5]);
});

// A last sample after a gap spans one spacing, not the gap to the window's end.
test('a heatmap last cell after a gap does not fill the trailing window', (t) => {
    t.mock.method(globalThis.document, 'createElement', element);
    const gapped = [...times.slice(0, 50), T0 + 500];
    const chart = configured(configureHeatmap, {
        opts: { id: 'h', title: 't', type: 'gauge', style: 'heatmap', format },
        time_data: gapped,
        data: gapped.map((_, i) => [i, 0, 1]),
        min_value: 0,
        max_value: 1,
        time_range: WINDOW,
    });
    const cells = [...chart.echart.renderToSVGString().matchAll(/<path d="M([\d.]+) [\d.]+l([\d.e+]+) 0/g)]
        .map((m) => [Number(m[1]), Number(m[2])]);
    // The paths include the grid background; the median width is a cell's.
    const widths = cells.map((c) => c[1]).sort((a, b) => a - b);
    const median = widths[Math.floor(widths.length / 2)];
    const lastCell = cells.reduce((a, c) => (c[0] > a[0] ? c : a));
    assert.ok(lastCell[1] <= median * 1.5, `last cell ${lastCell[1]} px, a cell ${median} px`);
});
