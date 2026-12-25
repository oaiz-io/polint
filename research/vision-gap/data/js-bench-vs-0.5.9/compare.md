## JS/TS call graph: `e04d06730ecf` against `0c5fde1a0c95`

### No types

| Package | Tier | Recall | ± | Precision | ± | F1 | ± |
|---|---|---|---|---|---|---|---|
| axios | exact | 68.6% | +24.0 | 100.0% | +0.0 | 81.4% | +19.7 |
| axios | exact + conservative | 90.2% | +5.8 | 94.6% | **-0.3** | 92.3% | +3.0 |
| axios | all | 90.2% | +0.7 | 94.6% | **-0.4** | 92.3% | +0.2 |
| zod | exact | 69.3% | +17.7 | 100.0% | +0.0 | 81.8% | +13.8 |
| zod | exact + conservative | 91.7% | +32.6 | 43.0% | **-42.4** | 58.5% | **-11.3** |
| zod | all | 91.7% | +0.0 | 43.0% | **-0.4** | 58.5% | **-0.4** |
| commander | exact | 10.7% | +0.0 | 100.0% | +0.0 | 19.3% | +0.0 |
| commander | exact + conservative | 98.7% | +4.7 | 95.4% | +1.1 | 97.1% | +2.9 |
| commander | all | 98.7% | +0.0 | 95.4% | +1.1 | 97.1% | +0.6 |
| async | exact | 72.4% | +21.4 | 100.0% | +0.0 | 84.0% | +16.4 |
| async | exact + conservative | 91.4% | +15.2 | 80.6% | +41.8 | 85.7% | +34.2 |
| async | all | 99.4% | +0.3 | 21.5% | +17.6 | 35.4% | +27.8 |
| chalk | exact | 59.7% | +0.0 | 100.0% | +0.0 | 74.8% | +0.0 |
| chalk | exact + conservative | 81.9% | +4.2 | 100.0% | +0.0 | 90.1% | +2.6 |
| chalk | all | 81.9% | +4.2 | 100.0% | +0.0 | 90.1% | +2.6 |
| dayjs | exact | 51.8% | +21.4 | 100.0% | +0.0 | 68.2% | +21.7 |
| dayjs | exact + conservative | 92.0% | +0.9 | 100.0% | +0.0 | 95.8% | +0.5 |
| dayjs | all | 92.0% | +0.9 | 100.0% | +0.0 | 95.8% | +0.5 |
| underscore | exact | 75.4% | +0.0 | 100.0% | +0.0 | 86.0% | +0.0 |
| underscore | exact + conservative | 96.2% | +0.0 | 50.1% | +0.0 | 65.9% | +0.0 |
| underscore | all | 96.2% | +0.0 | 50.1% | +0.0 | 65.9% | +0.0 |
| tune set, pooled | exact | 63.9% | +16.4 | 100.0% | +0.0 | 78.0% | +13.6 |
| tune set, pooled | exact + conservative | 92.1% | +17.2 | 60.6% | **-7.4** | 73.1% | +1.8 |
| tune set, pooled | all | 93.6% | +0.3 | 43.0% | +27.6 | 58.9% | +32.4 |
| co | exact | 54.5% | +0.0 | 100.0% | +0.0 | 70.6% | +0.0 |
| co | exact + conservative | 100.0% | +0.0 | 100.0% | +0.0 | 100.0% | +0.0 |
| co | all | 100.0% | +0.0 | 100.0% | +0.0 | 100.0% | +0.0 |
| pako | exact | 94.6% | +3.1 | 100.0% | +0.0 | 97.2% | +1.7 |
| pako | exact + conservative | 99.2% | +0.0 | 100.0% | +0.0 | 99.6% | +0.0 |
| pako | all | 99.2% | +0.0 | 100.0% | +0.0 | 99.6% | +0.0 |
| nanostores | exact | 31.1% | +0.0 | 100.0% | +0.0 | 47.4% | +0.0 |
| nanostores | exact + conservative | 68.9% | +0.0 | 94.7% | +0.0 | 79.8% | +0.0 |
| nanostores | all | 68.9% | +0.0 | 94.7% | +0.0 | 79.8% | +0.0 |
| express | exact | 19.9% | +0.0 | 100.0% | +0.0 | 33.2% | +0.0 |
| express | exact + conservative | 71.1% | +43.4 | 100.0% | +0.0 | 83.1% | +39.7 |
| express | all | 71.1% | +28.9 | 100.0% | +0.0 | 83.1% | +23.8 |
| immer | exact | 76.6% | +0.0 | 100.0% | +0.0 | 86.8% | +0.0 |
| immer | exact + conservative | 88.5% | +2.0 | 98.9% | +0.0 | 93.4% | +1.2 |
| immer | all | 88.5% | +2.0 | 98.9% | +0.0 | 93.4% | +1.2 |
| js-yaml | exact | 78.4% | +0.0 | 100.0% | +0.0 | 87.9% | +0.0 |
| js-yaml | exact + conservative | 81.7% | +0.0 | 100.0% | +0.0 | 89.9% | +0.0 |
| js-yaml | all | 81.7% | +0.0 | 100.0% | +0.0 | 89.9% | +0.0 |
| acorn | exact | 15.7% | +0.0 | 100.0% | +0.0 | 27.1% | +0.0 |
| acorn | exact + conservative | 98.9% | +0.6 | 95.4% | +0.0 | 97.1% | +0.3 |
| acorn | all | 98.9% | +0.1 | 95.2% | +0.0 | 97.0% | +0.0 |
| node-forge | exact | 42.0% | +17.2 | 100.0% | +0.0 | 59.2% | +19.4 |
| node-forge | exact + conservative | 92.9% | +4.9 | 88.5% | **-1.4** | 90.7% | +1.7 |
| node-forge | all | 92.9% | +0.2 | 88.5% | +0.0 | 90.7% | +0.1 |
| held-out set, pooled | exact | 42.3% | +10.0 | 100.0% | +0.0 | 59.4% | +10.7 |
| held-out set, pooled | exact + conservative | 92.4% | +4.4 | 92.0% | **-0.9** | 92.2% | +1.8 |
| held-out set, pooled | all | 92.4% | +1.1 | 92.0% | +0.1 | 92.2% | +0.6 |

### With types

| Package | Tier | Recall | ± | Precision | ± | F1 | ± |
|---|---|---|---|---|---|---|---|
| axios | exact | 68.6% | +24.0 | 100.0% | +0.0 | 81.4% | +19.7 |
| axios | exact + conservative | 90.4% | +1.0 | 94.6% | **-0.5** | 92.4% | +0.3 |
| axios | all | 90.4% | +0.6 | 94.6% | **-0.4** | 92.4% | +0.1 |
| zod | exact | 69.3% | +17.7 | 100.0% | +0.0 | 81.8% | +13.8 |
| zod | exact + conservative | 92.2% | +32.6 | 43.1% | **-42.4** | 58.8% | **-11.5** |
| zod | all | 92.2% | +0.0 | 43.1% | **-0.4** | 58.8% | **-0.4** |
| commander | exact | 10.7% | +0.0 | 100.0% | +0.0 | 19.3% | +0.0 |
| commander | exact + conservative | 98.7% | +0.3 | 95.4% | +0.9 | 97.1% | +0.6 |
| commander | all | 98.7% | +0.0 | 95.4% | +1.1 | 97.1% | +0.6 |
| async | exact | 72.4% | +21.4 | 100.0% | +0.0 | 84.0% | +16.4 |
| async | exact + conservative | 91.4% | +14.4 | 80.6% | +41.5 | 85.7% | +33.8 |
| async | all | 99.4% | +0.3 | 21.5% | +17.6 | 35.4% | +27.8 |
| chalk | exact | 59.7% | +0.0 | 100.0% | +0.0 | 74.8% | +0.0 |
| chalk | exact + conservative | 81.9% | +4.2 | 100.0% | +0.0 | 90.1% | +2.6 |
| chalk | all | 81.9% | +4.2 | 100.0% | +0.0 | 90.1% | +2.6 |
| dayjs | exact | 51.8% | +21.4 | 100.0% | +0.0 | 68.2% | +21.7 |
| dayjs | exact + conservative | 92.0% | +0.9 | 100.0% | +0.0 | 95.8% | +0.5 |
| dayjs | all | 92.0% | +0.9 | 100.0% | +0.0 | 95.8% | +0.5 |
| underscore | exact | 75.4% | +0.0 | 100.0% | +0.0 | 86.0% | +0.0 |
| underscore | exact + conservative | 96.2% | +0.0 | 50.1% | +0.0 | 65.9% | +0.0 |
| underscore | all | 96.2% | +0.0 | 50.1% | +0.0 | 65.9% | +0.0 |
| tune set, pooled | exact | 63.9% | +16.4 | 100.0% | +0.0 | 78.0% | +13.6 |
| tune set, pooled | exact + conservative | 92.4% | +15.7 | 60.6% | **-7.9** | 73.2% | +0.8 |
| tune set, pooled | all | 93.9% | +0.3 | 43.0% | +27.6 | 59.0% | +32.5 |
| co | exact | 54.5% | +0.0 | 100.0% | +0.0 | 70.6% | +0.0 |
| co | exact + conservative | 100.0% | +0.0 | 100.0% | +0.0 | 100.0% | +0.0 |
| co | all | 100.0% | +0.0 | 100.0% | +0.0 | 100.0% | +0.0 |
| pako | exact | 94.6% | +3.1 | 100.0% | +0.0 | 97.2% | +1.7 |
| pako | exact + conservative | 99.2% | +0.0 | 100.0% | +0.0 | 99.6% | +0.0 |
| pako | all | 99.2% | +0.0 | 100.0% | +0.0 | 99.6% | +0.0 |
| nanostores | exact | 31.1% | +0.0 | 100.0% | +0.0 | 47.4% | +0.0 |
| nanostores | exact + conservative | 68.9% | +0.0 | 94.7% | +0.0 | 79.8% | +0.0 |
| nanostores | all | 68.9% | +0.0 | 94.7% | +0.0 | 79.8% | +0.0 |
| express | exact | 19.9% | +0.0 | 100.0% | +0.0 | 33.2% | +0.0 |
| express | exact + conservative | 71.1% | +35.5 | 100.0% | +0.0 | 83.1% | +30.7 |
| express | all | 71.1% | +26.5 | 100.0% | +0.0 | 83.1% | +21.4 |
| immer | exact | 76.6% | +0.0 | 100.0% | +0.0 | 86.8% | +0.0 |
| immer | exact + conservative | 88.8% | +0.0 | 97.4% | +0.0 | 92.9% | +0.0 |
| immer | all | 88.8% | +0.0 | 97.4% | +0.0 | 92.9% | +0.0 |
| js-yaml | exact | 78.4% | +0.0 | 100.0% | +0.0 | 87.9% | +0.0 |
| js-yaml | exact + conservative | 81.7% | +0.0 | 100.0% | +0.0 | 89.9% | +0.0 |
| js-yaml | all | 81.7% | +0.0 | 100.0% | +0.0 | 89.9% | +0.0 |
| acorn | exact | 15.7% | +0.0 | 100.0% | +0.0 | 27.1% | +0.0 |
| acorn | exact + conservative | 98.9% | +0.1 | 95.4% | +0.0 | 97.1% | +0.0 |
| acorn | all | 98.9% | +0.1 | 95.2% | +0.0 | 97.0% | +0.0 |
| node-forge | exact | 42.0% | +17.2 | 100.0% | +0.0 | 59.2% | +19.4 |
| node-forge | exact + conservative | 92.9% | +4.4 | 88.5% | **-1.5** | 90.7% | +1.4 |
| node-forge | all | 92.9% | +0.2 | 88.5% | +0.0 | 90.7% | +0.1 |
| held-out set, pooled | exact | 42.3% | +10.0 | 100.0% | +0.0 | 59.4% | +10.7 |
| held-out set, pooled | exact + conservative | 92.5% | +3.6 | 91.9% | **-0.9** | 92.2% | +1.4 |
| held-out set, pooled | all | 92.5% | +0.9 | 91.9% | +0.1 | 92.2% | +0.5 |

Values are % of the observed calls (recall) and of the claimed targets at executed sites (precision); ± is percentage points against the base, bold for a loss. Precision is a lower bound: a run takes some paths only, so a target it did not call may still be a real one. F1 = 2PR / (P + R).

### Cost

| Package | Plan | CPU s (main → branch) | Wall s (main → branch) | Peak RSS MB (main → branch) |
|---|---|---|---|---|
| axios | no types | 2.57 → 0.66 (-74.3%) | 0.88 → 0.48 | 202 → 154 |
| axios | with types | 7.44 → 2.81 (-62.2%) | 2.91 → 1.67 | 343 → 264 |
| zod | no types | 11.41 → 3.94 (-65.5%) | 4.73 → 3.14 | 754 → 668 |
| zod | with types | 30.74 → 11.14 (-63.8%) | 21.00 → 7.32 | 1225 → 838 |
| commander | no types | 0.84 → 0.23 (-72.2%) | 0.44 → 0.23 | 109 → 83 |
| commander | with types | 3.27 → 1.61 (-50.8%) | 1.46 → 1.02 | 238 → 245 |
| async | no types | 6.36 → 0.84 (-86.8%) | 2.27 → 0.65 | 410 → 162 |
| async | with types | 20.68 → 2.91 (-85.9%) | 9.07 → 1.93 | 1315 → 302 |
| chalk | no types | 0.23 → 0.06 (-72.8%) | 0.15 → 0.06 | 50 → 48 |
| chalk | with types | 1.69 → 1.86 (+10.4%) | 1.28 → 4.40 | 221 → 226 |
| dayjs | no types | 0.19 → 0.10 (-49.5%) | 0.56 → 0.17 | 50 → 46 |
| dayjs | with types | 1.90 → 1.56 (-17.9%) | 2.28 → 1.30 | 226 → 230 |
| underscore | no types | 0.62 → 0.28 (-54.4%) | 0.40 → 0.28 | 76 → 65 |
| underscore | with types | 2.97 → 1.55 (-47.9%) | 2.19 → 1.05 | 232 → 230 |
| co | no types | 0.10 → 0.03 (-66.3%) | 0.08 → 0.02 | 38 → 38 |
| co | with types | 1.05 → 0.88 (-15.9%) | 0.53 → 0.51 | 200 → 199 |
| pako | no types | 0.83 → 0.24 (-70.4%) | 0.59 → 0.23 | 106 → 79 |
| pako | with types | 4.27 → 1.87 (-56.2%) | 1.87 → 1.23 | 250 → 244 |
| nanostores | no types | 0.30 → 0.10 (-68.6%) | 0.14 → 0.07 | 53 → 48 |
| nanostores | with types | 1.55 → 1.09 (-29.9%) | 0.83 → 0.65 | 232 → 226 |
| express | no types | 0.45 → 0.13 (-70.8%) | 0.20 → 0.13 | 69 → 58 |
| express | with types | 2.15 → 1.14 (-47.0%) | 0.99 → 0.71 | 225 → 224 |
| immer | no types | 0.74 → 0.20 (-72.8%) | 0.30 → 0.15 | 94 → 74 |
| immer | with types | 2.81 → 1.47 (-47.8%) | 1.22 → 0.90 | 245 → 237 |
| js-yaml | no types | 0.84 → 0.24 (-71.9%) | 0.38 → 0.19 | 105 → 82 |
| js-yaml | with types | 3.37 → 1.50 (-55.4%) | 1.44 → 0.96 | 236 → 238 |
| acorn | no types | 1.70 → 0.49 (-71.4%) | 0.79 → 0.47 | 180 → 132 |
| acorn | with types | 6.42 → 2.17 (-66.3%) | 2.45 → 1.44 | 326 → 248 |
| node-forge | no types | 7.46 → 2.06 (-72.4%) | 3.02 → 1.54 | 513 → 385 |
| node-forge | with types | 18.23 → 6.45 (-64.6%) | 7.45 → 4.40 | 874 → 551 |

One fact dump per package and plan, median of 1 runs, the two engines run in turn; `perf` may not count instructions on this machine, so the work column is CPU seconds (user plus system). Load average at the start 14.86 / 14.31 / 11.70, at the end 17.87 / 16.41 / 12.79; wall time moves with the machine's load.

- Wrong exact targets: 0 (main 0).
- Edges lost against main: 8 (all 8).
  - express, no types: call `lib/application.js:550` `this.get('view')` → `lib/application.js:472` left all
  - express, no types: call `lib/application.js:553` `this.get('view engine')` → `lib/application.js:472` left all
  - express, no types: call `lib/application.js:554` `this.get('views')` → `lib/application.js:472` left all
  - express, no types: call `lib/application.js:155` `this.get('env')` → `lib/application.js:472` left all
  - express, with types: call `lib/application.js:550` `this.get('view')` → `lib/application.js:472` left all
  - express, with types: call `lib/application.js:553` `this.get('view engine')` → `lib/application.js:472` left all
  - express, with types: call `lib/application.js:554` `this.get('views')` → `lib/application.js:472` left all
  - express, with types: call `lib/application.js:155` `this.get('env')` → `lib/application.js:472` left all
- Heuristic edges, no types (main → branch): tune 49,644 → 7,531; held-out 334 → 4.
- Heuristic edges, with types (main → branch): tune 50,366 → 7,757; held-out 382 → 26.
