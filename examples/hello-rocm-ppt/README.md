# 从材料到可编辑 PPT · hello-rocm 教学案例

[查看 8 页 PDF](preview.pdf) · [下载可编辑 PPTX](slides.pptx)

本示例的场景和演示数据改编自 Datawhale 的 [datawhalechina/hello-rocm](https://github.com/datawhalechina/hello-rocm) 仓库，具体来源为 [第 2.2.2 节《用 dashi-ppt-skill（大师 PPT）3 分钟生成原生可编辑 PPT》](https://github.com/datawhalechina/hello-rocm/blob/d154bc09d2a314d5bcefe874211128a8f32daf11/docs/zh/02-connect-tools/03-workbuddy-dashi-ppt.md)（dev_1.0，版本 d154bc0）。耗时、节省金额和准确率目标仅用于演示，未经独立审计。

本项目将教程中的办公案例整理为两套 AgentGenome SOP，重新编排了分镜、文案和页面。第 8 页标明了资料来源。渲染和导出使用 [Dashi PPT 0.4.5](https://github.com/chuspeeism/dashi-ppt-skill)，该工具的 AGPL-3.0-only 许可、源码及依赖许可保留在 PPT 包的运行库归档内。下方 MIT 声明适用于 hello-rocm 素材。

## 两个可独立使用的 SOP

| 安装包 | 输入 | 交付 |
| --- | --- | --- |
| [content-brief 1.0.0](content-brief.tar.gz) | request，需求和可选资料 | 摘录、复核记录和 brief.md |
| [dashi-ppt-v2 2.0.0](dashi-ppt-v2.tar.gz) | brief，已有材料或上一步的 brief.md | 分镜、锁定文案、版式引用、可编辑样稿，确认后交付 PPTX 和校验清单 |

已有材料时直接使用第二个包。组合运行时，将第一个包的 brief 输出原样绑定到第二个包的 brief 输入。两个包内均有 README、genome.yaml、节点验收器和正反样本。PPT 包内的冒烟测试使用两页精简样例，本目录另附完整八页成稿。

## 隔离试装

在本目录执行以下命令，仅检查安装与编译。可在临时目录的 packages 下查看解包后的 SOP。

```bash
store=$(mktemp -d)
for pkg in content-brief dashi-ppt-v2; do
  agentgenome package-install "$PWD/$pkg.tar.gz" --data-dir "$store"
  agentgenome compile "$pkg" --json --data-dir "$store"
done
```

模型节点使用 Qoder 的 dfmodel。仅提供选题时需宿主授权的公开检索与网页读取工具。PPT 渲染环境为 Linux x86-64、Bash、GNU tar、sha256sum、jq 1.6+、Python 3.11+、Node.js 20+、Chromium 和中文字体。正式交付前打开 draft.pptx 核对各页，部分装饰会转为图片。

## hello-rocm 许可声明

```text
MIT License

Copyright (c) 2025-present hello-rocm contributors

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
