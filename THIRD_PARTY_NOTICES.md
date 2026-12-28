# Third-Party Notices

This repository includes vector vehicle artwork, specification metadata, pricing table data, and gauge/engine/formula references adapted from **zoefix/agent-speed** under the MIT License.

## zoefix/agent-speed

- **Upstream Repository**: `https://github.com/zoefix/agent-speed`
- **Included / Adapted Assets**:
  - `crates/agent-speed/assets/vehicles/*.svg` (14 vehicle SVG assets: `idle`, `walk`, `bicycle`, `ebike`, `motorcycle`, `car`, `sportsCar`, `bulletTrain`, `raceCar`, `maglev`, `jetliner`, `fighterJet`, `hypersonic`, `rocket`)
  - `crates/agent-speed/assets/vehicles/vehicles.json`
  - `crates/agent-speed/assets/prices-schema-2.json` (authoritative model pricing schema & table)
  - Gauge layout, vehicle animation metadata, `SpeedEngine` / `Antigravity` parser logic, and `PerfFormula` references adapted into Rust
- **License**: MIT License

```text
MIT License

Copyright (c) 2026 zoefix

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
