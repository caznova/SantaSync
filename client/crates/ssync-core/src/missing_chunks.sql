SELECT idx FROM chunks WHERE node=?1 AND idx=0 AND ?2<=0 AND blob NOT IN (SELECT blob FROM local)
UNION ALL SELECT idx FROM missing_tail WHERE node=?1 AND idx>=?2
ORDER BY idx LIMIT 128
