# Real NOAA messages (tiny cut-outs)

Messages of the 2026-12-26 00Z runs, fetched by HTTP Range from the public NOAA buckets
(`noaa-gfs-bdp-pds`, `noaa-hrrr-bdp-pds`, `noaa-nbm-grib2-pds`) using the byte offsets of the
`.idx` files, then cut to a 12 x 10 point window with
`wgrib2 <msg> -ijsmall_grib <i0:i1> <j0:j1> <out>`. The cut keeps Sections 1 and 4 (product
definition template, statistical time range, probability / ensemble block) exactly as NOAA
wrote them; only the grid (Section 3) shrinks and the data are repacked with simple packing.
Each file keeps its messages in the order of the original file.

| file | source file, message numbers | window (i, j) |
|------|------------------------------|---------------|
| `gfs_20261226_00z_f009_apcp.grib2` | `gfs.t00z.pgrb2.0p25.f009` #596 `APCP:surface:6-9 hour acc fcst`, #597 `APCP:surface:0-9 hour acc fcst` | 600:611, 340:349 |
| `gfs_20261226_00z_f006_sel.grib2` | `gfs.t00z.pgrb2.0p25.f006` #9 `REFC:entire atmosphere`, #588 `UGRD:10 m above ground`, #626 `PWAT:entire atmosphere (considered as a single layer)`, #636 `TCDC:entire atmosphere:6 hour fcst`, #637 `TCDC:entire atmosphere:0-6 hour ave fcst` | 600:611, 340:349 |
| `hrrr_20261226_00z_f06_apcp.grib2` | `hrrr.t00z.wrfsfcf06.grib2` #84 `APCP:surface:0-6 hour acc fcst`, #90 `APCP:surface:5-6 hour acc fcst` | 200:211, 900:909 |
| `nbm_co_20261226_00z_f006_sel.grib2` | `blend.t00z.core.f006.co.grib2` #73 `APCP:surface:5-6 hour acc fcst:prob >0.254`, #74 `APCP:surface:0-6 hour acc fcst:prob >0.254`, #80 `TSTM:surface:5-6 hour acc fcst`, #93 `APCP:surface:5-6 hour acc fcst`, #94 `APCP:surface:0-6 hour acc fcst`, #96 `TCDC:surface:6 hour fcst`, #97 `TCDC:surface:6 hour fcst:ens std dev`, #186 `TMP:2 m above ground:6 hour fcst`, #187 `TMP:2 m above ground:6 hour fcst:ens std dev` | 200:211, 1100:1109 |

What they establish (checked against `wgrib2` in
`crates/grib2-parser/tests/verif_grib2_wgrib2.rs`, and against the model configs in
`crates/ingestion/tests/message_selection.rs`):

- GFS and HRRR carry two `APCP:surface` accumulations per file, identical in GRIB2 code and
  level and different only in their time window.
- GFS `REFC` and `TCDC` "entire atmosphere" are level type 10; GFS `PWAT` is level type 200.
- NBM lists the probability of precipitation (`APCP`, template 4.9, percent) before the
  precipitation amount (`APCP`, template 4.8, kg/m^2), and follows `TMP` and `TCDC` with an
  ensemble standard deviation (template 4.2) of the same code and level.
- `nbm_co_20261226_00z_f006_more.grib2` (messages 41, 66, 181 of the same NBM file): flat ice
  accumulation `FICEAC` (0/1/228), `WIND` over the layer "surface - 610 m above ground" (a
  second fixed surface) and the snow level `SNOWLVL` (NCEP local 0/19/236) at "0 m above mean
  sea level".
- `nbm_ptype_prob_8x8.grib2` (messages 76-79 of the same NBM file, cut to 8 x 8 points with
  `-ijsmall_grib 1000:1007 800:807`): the four precipitation-type probabilities, `PTYPE`
  (0/1/19), template 4.5, probability type 2, in file order `prob >=3 <4` (freezing rain),
  `>=1 <2` (rain), `>=8 <9` (ice pellets), `>=5 <7` (snow); "6 hour fcst" (instantaneous);
  values in percent (the full fields range 0-100: max 45.1, 100, 11.1, 100).

- `hrrr_20261226_00z_f06_uv.grib2` (WX-002; messages 28, 29, 77, 78 of
  `hrrr.t00z.wrfsfcf06.grib2`): `UGRD`/`VGRD:850 mb` cut at 1780:1791, 1040:1049 (north-east
  corner, meridian convergence about +22 degrees) followed by `UGRD`/`VGRD:10 m above ground`
  cut at 5:16, 1040:1049 (north-west corner, about -22 degrees). All four are `winds(grid)`
  (`res 8`). `hrrr_20261226_00z_f06_uv.wgrib2_earth.txt` is the earth-relative reference:
  each pair through
  `wgrib2 <pair> -new_grid_winds earth -new_grid_interpolation neighbor -new_grid lambert:262.5:38.5:38.5 <Lon1>:12:3000 <Lat1>:10:3000 <out>`
  (the cut-out's own grid, so nothing is interpolated; only the vectors are rotated), then
  `wgrib2 <out> -no_header -text` (one value per line, 120 per message, same message order).

One thing the cut does NOT preserve: `-ijsmall_grib` writes its output south to north
(scanning mode 0x40). The HRRR and NBM originals are that already; real GFS messages are
0x00 (north to south, "input WE:NS" in wgrib2), so the GFS fixtures must not be used as
evidence of GFS's row order.

The `.idx` lines of the same messages are quoted in the unit tests of
`services/downloader/src/grib_index.rs`.
