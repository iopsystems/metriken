# metriken-charts

Browser chart modules for metriken recordings, as files a server can embed and
serve. These are the charts the rezolus viewer draws: line, multi-series,
percentile scatter, heatmaps and histogram heatmaps, with zoom, tooltips,
event markers and display-mode (decimated) data.

The crate exports `ASSETS`, `ASSETS_PATH`, the `include_dir` crate, and the
`plot` module, which builds plot specs in Rust (see "Building a spec in
Rust").
`ASSETS` embeds `assets/` with `include_dir` 0.7 (re-exported as
`metriken_charts::include_dir`), and `ASSETS_PATH` names the directory on the
machine that built the crate:

- `assets/charts/`: ES modules. They import only from inside this directory.
  `charts/echarts.min.js` is Apache ECharts 6.1.0; see NOTICE.
- `assets/charts.css`: the chart card styles. It also holds rezolus viewer
  styles for the single-chart view, the cgroup and GPU selectors, the CPU
  topology diagram and compare mode, which a page that draws none of them can
  ignore.

## What a page provides

- `echarts` as a global: load `charts/echarts.min.js` before the modules,
  or your own ECharts. The modules were checked by hand against the bundled
  6.1.0 in the rezolus viewer (iopsystems/rezolus#1613); of the node tests,
  only `tests/min_y_span.test.mjs` loads ECharts.
- CSS custom properties on `document.documentElement`:
  - every property named in `CSS_MAP` in `charts/util/colormap.js`, with no
    fallback: an unset property reads as an empty string. The modules read
    them when they draw, except the five behind `SCATTER_PALETTE`
    (`--accent`, `--chart-cyan`, `--chart-teal`, `--chart-green`,
    `--chart-purple`), which are read once, when `charts/util/colormap.js` is
    first imported;
  - optionally `--chart-1` to `--chart-10` and `--cgroup-1` to `--cgroup-16`,
    the series palettes, which fall back to built-in colours and are also
    read once, at import;
  - for `charts.css`: `--bg`, `--bg-card`, `--bg-card-gradient`,
    `--bg-card-hover`, `--border-emphasis`, `--card-radius`,
    `--content-padding`, `--danger`, `--danger-fg`, `--fg-on-accent`,
    `--font-mono`, `--font-sans`, `--font-size-base`, `--font-size-sm`,
    `--font-size-xs`, `--shadow-glow`, `--shadow-lg`, `--success`,
    `--transition-base`, and, for the compare and topology styles,
    `--compare-*` and `--topo-*`.

  Set the properties before importing the modules. A later theme change does
  not reach the colours read at import.

  The rezolus viewer's `src/viewer/assets/lib/style.css` defines all of them
  for a light and a dark theme, except `--topo-border` and `--topo-numa-cols`,
  which have defaults in `charts.css`.
- A host, through `charts/host.js`. Every key is optional:

  | key | used for | without it |
  | --- | --- | --- |
  | `executePromQLRangeQuery`, `applyResultToPlot` | the line chart's "total" toggle | no toggle |
  | `fetchQuantileSpectrumForPlot` | the percentile chart's spectrum checkboxes | no checkboxes |
  | `getStepOverride` | gap detection at a coarser step | no step override |
  | `getThemeVersion` | redrawing on a theme change | redrawn on the next data or format change |
  | `getTimeZone` | `'local'` or `'utc'`: the zone of time-axis labels and tooltip timestamps; any other value is `'local'` | local time |
  | `redraw` | re-rendering the page after a chart changes shared zoom | nothing |
  | `eventsForChart`, `subscribeEvents` | event markers and tags | no events |
  | `eventEditingAllowed`, `openEventForm` | "+ Add Event" on a frozen tooltip | not offered |
  | `openEventInfo` | an event tag's popover | a click on a tag does nothing |

  `setChartHost({ ... })` merges over what earlier calls set and refuses an
  unknown key or a value that is not a function.

## Drawing a chart

```js
import { Chart, ChartsState } from './charts/chart.js';

const el = document.createElement('div');
el.className = 'chart';
container.appendChild(el);

const chart = new Chart({ spec, chartsState: new ChartsState(), interval: 1 });
chart.mount(el);    // draws when the element scrolls into view
chart.update({ spec: next, interval: 1 });
chart.destroy();    // before removing the element
```

`update` redraws when one of these differs from the last spec:

- `data`, compared by its length and, element by element, its first and last
  entries (for a line chart, the timestamps and the last series);
- `time_data`, `multiSeries` or `familyBand`;
- `time_range`, by its start and end;
- `promql_query_total`;
- `opts.format` or `series_names`, by identity;
- the host's theme version or time zone (`getTimeZone`).

It does not redraw for a spec changed in place, or for a change only to the
entries between the first and the last.

`spec` is a plot descriptor: `opts` (`id`, `title`, `type`, `format`, ...) and
`data` (`[timestamps_s, values...]`), or display-mode data written by
`applyDisplayToPlot` in `charts/display.js`. `ChartsState` holds zoom shared by
the charts given the same instance.

A spec may carry `time_range`, `[start, end]` in seconds of its time axis. The
chart then draws its time axis over that window instead of its data's extent,
and zoom percentages are fractions of the window. Set it to the window the page
fetched, including a drill-down's narrower window.

## Building a spec in Rust

A `Plot` describes what one chart shows and how: its query, metric type, unit
system and axis format. A `Chart` renders it. `metriken_charts::plot` builds
a `Plot` and serializes it with serde, as the `spec` a `Chart` takes.

`Plot::gauge`, `Plot::counter`, `Plot::histogram` and `Plot::histogram_latency`
return a `PlotBuilder`. Its methods set the presentation (`with_description`,
`with_log_scale`, `with_min_y_span`, `range` and the rest), the total query
(`with_total_query`) and the scope (`with_scope`), and `build(query)` returns
the `Plot`. Three enums name what the chart modules accept, and tests fail if
they differ from the JS:

- `Unit`: the keys of `UNIT_SYSTEMS` in `charts/util/units.js`.
- `HistogramView`: how a histogram plot is drawn (`percentiles`, `buckets`,
  `quantile_heatmap`), passed to `Plot::histogram`.
- `ChartStyle`: the styles `charts/chart.js` dispatches on, passed to
  `with_style`.

Each is `#[non_exhaustive]` and parses from its JSON name with `FromStr`.

```rust
use metriken_charts::{Plot, Unit};

let plot = Plot::counter("Requests/s", "requests", Unit::Rate)
    .with_description("All endpoints")
    .build("sum(irate(requests[5m]))");
let spec = serde_json::to_string(&plot)?;
```

A serialized `Plot` has `data: []`. The page runs the query, wrapped by
`buildHistogramQuery` in `charts/metric_types.js` for a histogram plot, and
writes the result into `data` or, in display mode, through
`applyDisplayToPlot`, before it hands the spec to a chart.

Placing plots on a page is not in this crate: grouping them into sections, a
plot's width in the page's grid, and a second query for comparing two
recordings. A page that needs extra fields in the spec can serialize a
struct that holds the `Plot` under `#[serde(flatten)]` beside them.
`charts/source_metric.js` sets `width: 'full'` in the spec it builds, for a
page whose layout reads it.

## Stored units

Each unit system formats values in one base: `time` in nanoseconds, `bytes`
and `datarate` in bytes, `percentage` as a fraction from 0 to 1. A series
stored in another unit names it in `opts.format.unit`, as the storage key
`unit` spells it (`seconds`, `kibibytes`, `percent`; `STORED_UNITS` in
`charts/util/units.js` lists them). The chart multiplies each value into the
base before formatting it. Line, multi-series and percentile (dots and
decimated bands) axes and tooltips, and heatmap and quantile heatmap
tooltips and colour legends, apply it:

| `format` | value | shown |
| --- | --- | --- |
| `{ unit_system: 'time' }` | `250000000` | `250 ms` |
| `{ unit: 'seconds' }` | `0.25` | `250 ms` |
| `{ unit: 'kibibytes' }` | `4` | `4 KB` |
| `{ unit: 'percent' }` | `45` | `45 %` |
| `{ unit: 'kibibytes', unit_system: 'datarate' }` | `4` | `4.1 KB/s` |
| `{ unit: 'nanoseconds', unit_system: 'percentage' }` | `0.45` | `45 %` |

`unit` is the unit of the values the query returns; set it only when the
query has not rescaled them. A `unit_system` of another dimension ignores
it, as in the last row, where the query has divided a nanosecond counter's
rate by 1e9. With no `unit_system`, the unit's own system is used.
`range` and `min_y_span` stay in the unit. In Rust,
`PlotBuilder::with_stored_unit` sets it.

`specForSourceMetric` draws a counter in a bytes unit as `datarate` and one
in `bits` as `bitrate`, with the unit. A counter in a time unit is time per
second, so its query divides the rate by `1e9 / factor` (nothing for
`seconds`) and it is drawn as `percentage`, without the unit. A `bits`
gauge is drawn as a count of bits, without the unit, since `bitrate` is a
rate.

## Display mode

`charts/display.js` decodes the binary bodies that rezolus's `display_wire`
encoder writes (`decodeDisplayBinary`, `decodeHeatmapBinary`), keeps decoded
responses in a per-query tile cache (`tileLookup`, `tileStore`,
`clearDisplayTiles`), and writes a response into a plot spec
(`applyDisplayToPlot`). It does not fetch; the page does.

## Tests

The chart code has node tests, which the published crate does not include:

```sh
node --test metriken-charts/tests/*.mjs
```

`tests/charts_boundary.test.mjs` fails when a module under `assets/charts/`
names a path outside it or uses a Mithril global.
