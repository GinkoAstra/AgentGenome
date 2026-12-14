# 根据日志索引生成归档预演清单

把已有的 scan_stale_logs.py 封装成可复用流程。脚本源码与合成数据在 existing_materials 的 embedded_script_contents 和 sample_inputs 中。

输入 log_index 是 JSON 数组。列出超过 14 天的 .gz 日志，排除最近一次失败构建关联的日志。输出 plan，包含按名称排序的 candidates 和预计可释放的 bytes。刚好 14 天、未压缩和关联失败构建的记录都要保留。

只读预演。示例数据应只选中 build-01.gz，预计 1024 字节。把未来的实际清理和清理前的人工审批记在后续计划里。本轮只生成清单，不访问真实目录。
