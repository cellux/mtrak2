;; The user-facing DSP graph vocabulary.
;;
;; This library is compiled by the engine and layered over the low-level `dsp`
;; primitives that Rust injects. Rust owns only the primitives (node
;; construction, type inference, compilation); the names, composition, literal
;; coercion, and `midi->hz` live here as ordinary inspectable Fennel.

;; A number is a scalar literal; anything else is already a graph node.
(fn scalar [x]
  (if (= (type x) :number) (dsp.const x) x))

(fn input [name]
  (dsp.input name))

(fn seconds [value]
  (dsp.seconds (scalar value)))

(fn beats [value]
  (dsp.beats (scalar value)))

(fn ticks [value]
  (dsp.ticks (scalar value)))

(fn sine [freq]
  (dsp.sine (scalar freq)))

(fn adsr [attack decay sustain sustain-duration release]
  (dsp.adsr (scalar attack) (scalar decay) (scalar sustain)
            (scalar sustain-duration) (scalar release)))

(fn mul [left right]
  (dsp.mul (scalar left) (scalar right)))

(fn graph [signal]
  (dsp.graph signal))

(fn poly [voices mode voice-graph]
  (dsp.poly voice-graph voices mode))

(fn voice [voice-graph params]
  (dsp.voice voice-graph params))

(fn midi->hz [note]
  (* 440 (^ 2 (/ (- note 69) 12))))

{:input input
 :seconds seconds
 :beats beats
 :ticks ticks
 :sine sine
 :adsr adsr
 :mul mul
 :graph graph
 :poly poly
 :voice voice
 :midi->hz midi->hz}
