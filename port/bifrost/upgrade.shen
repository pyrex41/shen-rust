(target "sys.shen")

(insert-after bifrost-check-symbol-p symbol?)
(define bifrost-check-symbol-p
  -> (and (symbol? alpha) (not (symbol? true))))

(insert-after bifrost-check-hash hash)
(define bifrost-check-hash
  -> (= (hash [a 1] 97) (hash [a 1.0] 97)))

(insert-after bifrost-check-not not)
(define bifrost-check-not
  -> (= (not false) true))

(insert-after (call if) bifrost-check-not)
(if (and (bifrost-check-symbol-p) (and (bifrost-check-hash) (bifrost-check-not)))
    (output "BIFROST-PASS shen-rust ~A~%" (version))
    (simple-error "shen-rust kernel contract failed"))
