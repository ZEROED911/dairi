# Notices

DAIRI is licensed under GPL-3.0-or-later. See LICENSE.

- The adaptive DirectStorage staging policy takes inspiration from the staging floors in
  [upstream PR #80](https://github.com/VGLALALA/vodka-rdna/pull/80),
  adapted there from [PR #107](https://github.com/VictoryX-dev/Revive/pull/107).
  The DAIRI implementation applies the budget to its own scheduler and reduces it under commit pressure.
- Precise UAV fences and remaining-subresource range handling take inspiration from
  MrEikka and the jaxe project at commit 7f9a303. DAIRI uses its own control-flow
  analysis and the actual host texture shape.
- The portable release includes component-specific notices in the licenses directory.

## fast-bcpack

DAIRI uses SergeAx fast-bcpack 0.2.0 under MIT. Its upstream notices credit
bcpack-rs, silicon-rans, BC2 and BC6H reconstruction, and bcdec.

Copyright (c) 2026 Ahmet Dedeler
Copyright (c) Microsoft Corporation.
Copyright (c) 2026 Xbox2Windows contributors
Copyright (c) 2026 HolyRoses
Copyright (c) 2022 Sergii Kudlai

MIT License

Copyright (c) 2026 Sergey Aksenov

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
