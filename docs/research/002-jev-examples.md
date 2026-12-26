# choice(单选)
curl -s --location 'https://maas-api.antdigital.com/v1/systemone' \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer $API_KEY' \
  --data '{
    "model": "lingdt-decision-fast-1.0",
    "state": {
      "situation": "同一笔订单被扣款两次，客服承诺 3 个工作日内退款，一周过去仍未到账。",
      "order": "SO-10086",
      "amount": "199元"
    },
    "questions": {
      "department": {
        "type": "choice",
        "instructions": "该工单应由哪个部门处理？",
        "criteria": {
          "billing": "账单、扣款、退款问题",
          "shipping": "物流与配送问题",
          "account": "账号与登录问题",
          "other": "以上均不匹配或信息不足"
        }
      }
    }
  }'

  # noul(判断)
  curl -s --location 'https://maas-api.antdigital.com/v1/systemone' \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer $API_KEY' \
  --data '{
    "model": "lingdt-decision-fast-1.0",
    "state": [
      "客户：同一笔订单被扣款两次。",
      "客服：3 个工作日内退款。",
      "客户：一周过去仍未到账。"
    ],
    "questions": {
      "refund": {
        "type": "noul",
        "instructions": "是否存在应退未退的款项？",
        "criteria": {
          "false": "款项已退或无需退款",
          "true": "存在应退未退的款项"
        }
      }
    }
  }'

  # score(打分)
  curl -s --location 'https://maas-api.antdigital.com/v1/systemone' \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer $API_KEY' \
  --data '{
    "model": "lingdt-decision-fast-1.0",
    "state": {
      "situation": "同一笔订单被扣款两次，多扣了我199元，客服承诺 3 个工作日内退款，一周过去仍未到账。",
      "order": "SO-10086",
      "amount": "199元"
    },
    "questions": {
      "severity": {
        "type": "score",
        "instructions": "该客诉的严重程度属于哪一档？",
        "criteria": [
          "一般：咨询问题，未造成实际资金损失",
          "较严重：款项异常，仍在承诺处理时限内",
          "严重：资金被占用，且已超过承诺处理时限",
          "非常严重：大范围资金异常或造成业务中断"
        ]
      }
    }
  }'

  # multi-choice(多选)
  curl -s --location 'https://maas-api.antdigital.com/v1/systemone' \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer $API_KEY' \
  --data '{
    "model": "lingdt-decision-fast-1.0",
    "state": {
      "situation": "同一笔订单被扣款两次，多扣了我199元，客服承诺 3 个工作日内退款，一周过去仍未到账。",
      "order": "SO-10086",
      "amount": "199元"
    },
    "questions": {
      "tags": {
        "type": "multi-choice",
        "instructions": "选择工单描述中有明确证据支持的所有标签。",
        "criteria": {
          "overcharge": "重复扣款或多收款",
          "refund_delay": "超过承诺的退款时限仍未到账",
          "vip": "明确提及重要或高级客户身份",
          "fraud_risk": "明确提及盗刷、诈骗或欺诈线索"
        }
      }
    }
  }'

  
#slot
curl -s -i --location 'https://maas-api.antdigital.com/v1/systemone' \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer $API_KEY' \
  --data '{
  "model": "lingdt-decision-fast-1.0",
  "state": "明天从北京去上海，订单被重复扣款199元，客户申请退款。",
  "fields": {
    "travel_date": {
      "type": "text",
      "instructions": "The exact contiguous wording in the query that fills the slot 'travel_date'. Copy the characters verbatim from the query; do not paraphrase, normalise or add punctuation. If the query does not state it, leave it empty."
    },
    "fromloc.city_name": {
      "type": "text",
      "instructions": "The exact contiguous wording in the query that fills the slot 'fromloc.city_name'. Copy the characters verbatim from the query; do not paraphrase, normalise or add punctuation. If the query does not state it, leave it empty."
    },
    "toloc.city_name": {
      "type": "text",
      "instructions": "The exact contiguous wording in the query that fills the slot 'toloc.city_name'. Copy the characters verbatim from the query; do not paraphrase, normalise or add punctuation. If the query does not state it, leave it empty."
    },
    "overcharge_amount": {
      "type": "text",
      "instructions": "The exact contiguous wording in the query that fills the slot 'overcharge_amount'. Copy the characters verbatim from the query; do not paraphrase, normalise or add punctuation. If the query does not state it, leave it empty."
    },
    "order_id": {
      "type": "text",
      "instructions": "The exact contiguous wording in the query that fills the slot 'order_id'. Copy the characters verbatim from the query; do not paraphrase, normalise or add punctuation. If the query does not state it, leave it empty."
    }
  }
}'