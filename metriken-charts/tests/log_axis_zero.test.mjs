import { afterEach, test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';

// iopsystems/metriken#431: on a percentile chart with a log y-axis, a 0 in any
// series (band base, median, dot) made ECharts 5.4 compute the extent [1, 10],
// so every positive value left the plot. The vendored ECharts 6.1.0 leaves the
// 0 out of the extent instead, and returns [1, 10] only when every value is 0,
// so the tests below check the option the chart builds rather than relying on
// the extent ECharts computes. The chart now sets the axis min to the
// decade floor of the smallest positive value drawn, draws values of 0 or
// less at that floor marked as clamped (true value in value[2]), and shows a
// notice when it has no positive value. Linear charts are unchanged.
const support = await import('./support/percentile_option.mjs');
const { capturedOption, serialise, bandColumns, times, T0, N } = support;

function fakeElement() {
    return {
        classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
        style: {},
        children: [],
        querySelector: () => null,
        querySelectorAll: () => [],
        appendChild: (c) => c,
        insertBefore: (c) => c,
        removeChild() {},
        remove() {},
        addEventListener() {},
        removeEventListener() {},
        setAttribute() {},
        getBoundingClientRect: () => ({ width: 600, height: 300, left: 0, top: 0 }),
        getContext: () => new Proxy({}, { get: () => () => ({ addColorStop() {} }), set: () => true }),
    };
}
globalThis.document.createElement = globalThis.document.createElement || (() => fakeElement());

const echarts = createRequire(import.meta.url)('../assets/charts/echarts.min.js');
echarts.setPlatformAPI({ measureText: (text) => ({ width: text.length * 7 }) });
const { Chart, ChartsState } = await import('../assets/charts/chart.js');
const { configureScatterChart } = await import('../assets/charts/scatter.js');
const { COLORS } = await import('../assets/charts/base.js');
const { createAxisLabelFormatter } = await import('../assets/charts/util/units.js');
const { decadeFloor } = await import('../assets/charts/util/log_axis.js');

const LOG = { unit_system: 'time', log_scale: true };
const at = (i) => (T0 + i) * 1000;

// p50 medians from 1e6 to 1e9, p99 a decade above; every band base is 0.
const P50 = [1e6, 3e6, 1e7, 3e7, 1e8, 3e8, 6e8, 1e9];
const P99 = P50.map((v) => v * 10);
// One median of 0 among positives whose smallest is 3.2e6.
const P50_ONE_ZERO = [5e6, 3.2e6, 0, 8e6, 1e7, 2e7, 4e6, 6e6];

const bandOption = (medians, format = LOG, extra = {}) => capturedOption(configureScatterChart, {
    data: [times(), ...medians],
    format,
    boxplot: bandColumns(medians, extra),
});

const medianLine = (option, name) => option.series.find((s) => s.name === name && !s.stack && !s.silent);

test('decadeFloor maps a value to the power of ten at or below it', () => {
    assert.equal(decadeFloor(1e6), 1e6);
    assert.equal(decadeFloor(999999), 1e5);
    assert.equal(decadeFloor(3.2e6), 1e6);
    assert.equal(decadeFloor(1e-3), 1e-3);
    assert.equal(decadeFloor(0.05), 0.01);
});

test('(a) band bases of 0 with medians in [1e6, 1e9]: the log axis starts at 1e6', () => {
    const { option, chart } = bandOption([P50, P99]);
    assert.equal(option.yAxis.type, 'log');
    assert.equal(option.yAxis.min, 1e6);
    assert.equal(chart._logAxisMin, 1e6);
    // The band bases are drawn from the floor.
    const bases = option.series.filter((s) => s.stack && !s.areaStyle);
    assert.ok(bases.length > 0);
    for (const b of bases) for (const [, v] of b.data) assert.equal(v, 1e6);
});

test('(b) one median of 0: the axis starts at the decade floor and the 0 is drawn there, clamped, with raw 0', () => {
    const { option } = bandOption([P50_ONE_ZERO]);
    assert.equal(option.yAxis.min, 1e6, 'decade floor of 3.2e6');
    const line = medianLine(option, 'p50');
    const zero = line.data[2];
    assert.deepEqual(zero.value, [at(2), 1e6, 0]);
    assert.equal(zero.itemStyle.color, COLORS.clamped);
    // Positive medians are unchanged and unmarked.
    assert.deepEqual(line.data[1], [at(1), 3.2e6]);

    // The tooltip shows the true value 0, not the floor.
    const fmt = createAxisLabelFormatter('time', 2, 1);
    const html = option.tooltip.formatter([{ seriesName: 'p50', value: zero.value, marker: '' }]);
    assert.ok(html.includes(fmt(0)), `tooltip shows ${fmt(0)}`);
    assert.ok(!html.includes(fmt(1e6)), 'tooltip does not show the floor');
    assert.ok(html.includes(COLORS.clamped), 'row in the clamped colour');
});

test('(c) all values 0: the chart shows a notice instead of an axis', () => {
    const zeros = new Array(N).fill(0);
    const { option } = bandOption([zeros, zeros], LOG, { max: zeros });
    assert.equal(option.graphic[0].style.text, 'all values are zero');
    assert.deepEqual(option.series, []);
    assert.equal(option.yAxis.show, false);

    // Native-resolution (dots) path too.
    const native = capturedOption(configureScatterChart, { data: [times(), zeros, zeros], format: LOG }).option;
    assert.equal(native.graphic[0].style.text, 'all values are zero');
    assert.deepEqual(native.series, []);
});

test('(d) a linear-axis percentile chart builds the same option as before the change', () => {
    // fixtures/linear_percentile_options.json was written by running the
    // pre-change scatter.js on the same inputs (support/percentile_option.mjs).
    const fixture = JSON.parse(readFileSync(new URL('./fixtures/linear_percentile_options.json', import.meta.url)));
    const band = serialise(capturedOption(configureScatterChart, support.linearBand()).option);
    const scatter = serialise(capturedOption(configureScatterChart, support.linearScatter()).option);
    assert.deepEqual(band, fixture.band);
    assert.deepEqual(scatter, fixture.scatter);
    assert.equal(band.yAxis.min, null);
    assert.equal(band.graphic, undefined);
});

test('native-resolution dots: a 0 is drawn at the floor, clamped, and kept out of the OOB band', () => {
    const p50 = [0, 2e6, 3e6, 0, 5e6, 4e6, 3e6, 2e6];
    const p99 = [1e7, 2e7, 9e9, 1e7, 2e7, 1e7, 3e7, 2e7]; // 9e9 is over range.max
    const { option, chart } = capturedOption(configureScatterChart, {
        data: [times(), p50, p99],
        format: { ...LOG, range: { max: 1e9 } },
        seriesIntervals: [p50.map((v) => [v * 0.5, v * 1.5]), p99.map((v) => [v * 0.5, v * 1.5])],
    });
    assert.equal(option.yAxis.min, 1e6, 'decade floor of the smallest positive (interval edge 1e6)');
    assert.equal(chart._logAxisMin, 1e6);
    assert.ok(chart._oobAxisMax > 1e9, 'OOB band active');
    const dots = option.series.find((s) => s.type === 'scatter' && s.name === 'p50');
    assert.deepEqual(dots.data[0].value, [at(0), 1e6, 0]);
    assert.equal(dots.data[0].itemStyle.color, COLORS.clamped);
    const p99dots = option.series.find((s) => s.type === 'scatter' && s.name === 'p99');
    assert.equal(p99dots.data[2].value[1], (() => { const l = Math.log10(1e9); return 10 ** (l + 0.15); })(), 'over-range value still in the OOB band');
    // The 0-edged uncertainty band is drawn from the floor.
    const bandBases = option.series.filter((s) => s.stack && String(s.stack).startsWith('band-') && !s.areaStyle);
    for (const b of bandBases) for (const [, v] of b.data) if (v != null) assert.ok(v >= 1e6, `band edge ${v}`);
});

// ── through the vendored ECharts ────────────────────────────────────────────

const rendered = [];
afterEach(() => {
    while (rendered.length) rendered.pop().dispose();
});

function rendered_chart(data, format, spec = {}) {
    const echart = echarts.init(null, null, { renderer: 'svg', ssr: true, width: 600, height: 300 });
    rendered.push(echart);
    const chart = new Chart({
        spec: { opts: { id: 'c', title: 't', type: 'histogram', style: 'scatter', format }, data, ...spec },
        chartsState: new ChartsState(),
        interval: 1,
    });
    chart.echart = echart;
    chart.domNode = fakeElement();
    configureScatterChart(chart);
    return chart;
}
const yExtent = (chart) => chart.echart.getModel().getComponent('yAxis').axis.scale.getExtent();

test('ECharts draws the banded log chart from 1e6, and a default-zoom rescale keeps it', () => {
    const boxplot = bandColumns([P50_ONE_ZERO, P99]);
    const chart = rendered_chart([times(), P50_ONE_ZERO, P99], LOG,
        { series_names: ['0.5', '0.99'], boxplot, boxplotDecimated: true });
    assert.equal(yExtent(chart)[0], 1e6);
    assert.ok(yExtent(chart)[1] >= 1e10, `extent ${yExtent(chart)}`);
    chart._rescaleYAxis();
    assert.equal(yExtent(chart)[0], 1e6, 'after a default-zoom rescale');
});

test('zooming a log dots chart counts a 0 at the floor, not as an axis min of 0', () => {
    const p50 = [3e6, 4e6, 0, 0, 5e6, 6e6, 4e6, 3e6];
    const chart = rendered_chart([times(), p50, p50.map((v) => v * 10 || 2e7)], LOG, { series_names: ['0.5', '0.99'] });
    assert.equal(yExtent(chart)[0], 1e6);
    const zoom = { start: 25, end: 75 };
    chart.chartsState.zoomLevel = zoom;
    chart._applyZoom(zoom);
    const [min, max] = yExtent(chart);
    assert.ok(min > 0 && min <= 1e6, `zoomed extent ${min},${max} keeps the floor in view`);
    // The rescale writes a positive min below the floor. (ECharts ignores a
    // min of 0 on a log axis and falls back to the data extent, so the extent
    // alone would not show a 0 counted as 0.)
    const set = chart.echart.getOption().yAxis[0].min;
    assert.ok(set > 0 && set <= 1e6, `zoomed axis min ${set}`);
});
