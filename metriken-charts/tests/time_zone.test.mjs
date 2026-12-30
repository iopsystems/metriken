import { afterEach, test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

// The host's getTimeZone ('local' or 'utc') sets the zone of the absolute
// times a chart prints: its time-axis labels and its tooltip timestamps.
//
// The process runs in a zone eight hours behind UTC in January, so the
// timestamps below fall on a different date in local time than in UTC.
process.env.TZ = 'America/Los_Angeles';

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
const { setChartHost, resetChartHost } = await import('../assets/charts/host.js');
const { formatDateTime } = await import('../assets/charts/util/utils.js');
const { boxplotChartOption } = await import('../assets/charts/boxplot.js');
const { Chart, ChartsState } = await import('../assets/charts/chart.js');

// 2024-01-02 03:04:05.678 UTC is 2024-01-01 19:04:05.678 in Los Angeles.
const TS = Date.UTC(2024, 0, 2, 3, 4, 5, 678);

const rendered = [];
afterEach(() => {
    resetChartHost();
    while (rendered.length) rendered.pop().dispose();
});

test('the process runs in a zone where the local and UTC dates differ', () => {
    const d = new Date(TS);
    assert.equal(d.getTimezoneOffset(), 480);
    assert.notEqual(d.getDate(), d.getUTCDate());
});

test('formatDateTime prints the local date and time with no host', () => {
    assert.equal(formatDateTime(TS), '2024-01-01 19:04:05<span style="font-size: .8em;">.678</span>');
});

test('formatDateTime prints the UTC date and time under utc', () => {
    setChartHost({ getTimeZone: () => 'utc' });
    assert.equal(formatDateTime(TS), '2024-01-02 03:04:05<span style="font-size: .8em;">.678</span>');
});

test('formatDateTime reads any other zone as local', () => {
    for (const zone of ['UTC', 'Etc/UTC', '', null, undefined, 0]) {
        setChartHost({ getTimeZone: () => zone });
        assert.equal(formatDateTime(TS - 678), '2024-01-01 19:04:05', String(zone));
    }
});

test('formatDateTime takes an explicit zone over the host', () => {
    setChartHost({ getTimeZone: () => 'utc' });
    assert.equal(formatDateTime(TS - 678, 'local'), '2024-01-01 19:04:05');
    resetChartHost();
    assert.equal(formatDateTime(TS - 678, 'utc'), '2024-01-02 03:04:05');
});

test('formatDateTime takes every field from the one zone', () => {
    // 2023-12-31 20:40:05 UTC is 2024-01-01 02:10:05 in Kolkata: the year,
    // month, day, hour and minute all differ.
    const ts = Date.UTC(2023, 11, 31, 20, 40, 5);
    const zone = process.env.TZ;
    process.env.TZ = 'Asia/Kolkata';
    try {
        assert.equal(formatDateTime(ts, 'local'), '2024-01-01 02:10:05');
        assert.equal(formatDateTime(ts, 'utc'), '2023-12-31 20:40:05');
    } finally {
        process.env.TZ = zone;
    }
});

// A chart whose echart renders to an SVG string. initEchart reaches the
// global echarts, as on a page.
function fakeElement() {
    return {
        classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
        style: {},
        querySelector: () => null,
        querySelectorAll: () => [],
        appendChild: () => {},
        addEventListener() {},
        removeEventListener() {},
        getContext: () => ({ fillRect() {}, drawImage() {}, clearRect() {} }),
        setAttribute() {},
        remove() {},
    };
}

globalThis.echarts = {
    init() {
        const echart = echarts.init(null, null, { renderer: 'svg', ssr: true, width: 600, height: 300 });
        rendered.push(echart);
        return echart;
    },
};

function newChart(spec) {
    const chart = new Chart({ spec, chartsState: new ChartsState(), interval: 1 });
    chart.domNode = fakeElement();
    return chart;
}

// Ten minutes of one-second rows starting at TS (whole seconds).
const T0 = Math.floor(TS / 1000);
const times = Array.from({ length: 600 }, (_, i) => T0 + i);
const format = { unit_system: 'count' };
const lineSpec = () => ({
    opts: { id: 'c', title: 't', type: 'gauge', style: 'line', format },
    data: [times, times.map((_, i) => i % 7)],
});
const heatmapSpec = () => ({
    opts: { id: 'h', title: 't', type: 'gauge', style: 'heatmap', format },
    time_data: times,
    data: times.map((_, i) => [i, 0, i % 3]),
    min_value: 0,
    max_value: 2,
});

// The x-axis tick labels in the rendered SVG: `HH:mm` texts.
const axisLabels = (echart) => [...echart.renderToSVGString().matchAll(/>(\d\d:\d\d)</g)].map((m) => m[1]);

const tooltipHtml = (chart) => {
    const formatter = chart.echart.getOption().tooltip[0].formatter;
    return formatter([{ value: [TS, 1], seriesName: 'a', marker: '' }]);
};

test('with no host the axis is labelled in local time', () => {
    const chart = newChart(lineSpec());
    chart.initEchart();
    const labels = axisLabels(chart.echart);
    assert.ok(labels.length > 0);
    assert.ok(labels.every((l) => l.startsWith('19:')), labels.join(' '));
    assert.equal(chart.echart.getOption().useUTC, false);
});

for (const [name, spec, eventFor] of [
    ['line chart', lineSpec, (chart) => tooltipHtml(chart)],
    ['heatmap', heatmapSpec, (chart) => chart.echart.getOption().tooltip[0].formatter({ data: [TS, 0, 0, null, 1] })],
]) {
    test(`a ${name} already drawn takes up a change of zone on update, keeping its zoom`, (t) => {
        t.mock.method(globalThis.document, 'createElement', fakeElement);
        const chart = newChart(spec());
        chart.initEchart();
        assert.ok(axisLabels(chart.echart).every((l) => l.startsWith('19:')));
        assert.match(eventFor(chart), /2024-01-01 19:04:05/);

        chart.chartsState.setZoom({ start: 20, end: 80 }, { source: 'local' });
        chart._applyZoom(chart.chartsState.zoomLevel);

        setChartHost({ getTimeZone: () => 'utc' });
        // The same spec: only the zone changed.
        chart.update({ spec: chart.spec, interval: 1 });
        const labels = axisLabels(chart.echart);
        assert.ok(labels.length > 0);
        assert.ok(labels.every((l) => l.startsWith('03:')), labels.join(' '));
        assert.match(eventFor(chart), /2024-01-02 03:04:05/);
        const dz = chart.echart.getOption().dataZoom[0];
        assert.deepEqual([dz.start, dz.end], [20, 80]);

        // And back.
        resetChartHost();
        chart.update({ spec: chart.spec, interval: 1 });
        assert.ok(axisLabels(chart.echart).every((l) => l.startsWith('19:')));
    });
}

test('a chart is not configured again while the zone stays the same', () => {
    setChartHost({ getTimeZone: () => 'utc' });
    const chart = newChart(lineSpec());
    chart.initEchart();
    let configured = 0;
    const configure = chart.configureChartByType.bind(chart);
    chart.configureChartByType = () => { configured++; configure(); };
    chart.update({ spec: chart.spec, interval: 1 });
    assert.equal(configured, 0);
});

test('a chart created before a change of zone and drawn after it draws in the new zone', () => {
    const chart = newChart(lineSpec());
    setChartHost({ getTimeZone: () => 'utc' });
    // The element scrolls into view.
    chart.initEchart();
    assert.ok(axisLabels(chart.echart).every((l) => l.startsWith('03:')));
    // Drawn in the zone it records, so the next update with the same spec
    // does not reconfigure.
    let configured = 0;
    const configure = chart.configureChartByType.bind(chart);
    chart.configureChartByType = () => { configured++; configure(); };
    chart.update({ spec: chart.spec, interval: 1 });
    assert.equal(configured, 0);
});

test('boxplotChartOption sets useUTC from the host', () => {
    assert.equal(boxplotChartOption({ series: [] }).useUTC, false);
    setChartHost({ getTimeZone: () => 'utc' });
    assert.equal(boxplotChartOption({ series: [] }).useUTC, true);
});
