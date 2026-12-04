;; Built-in macro 03: an eight-voice polyphonic sine synthesizer.
;;
;; It defines a single-voice graph and wraps it in a fixed pool. `run` starts a
;; voice from the first two argument bytes (MIDI note and velocity); the third
;; is ignored.

(local sine-voice
  (graph
    (mul
      (sine (input :freq))
      (mul
        (input :amp)
        (adsr
          (seconds 0.01)
          (seconds 0.08)
          0.7
          (seconds 0.12)
          (seconds 0.1))))))

(local poly-sine (poly 8 :oldest sine-voice))

(fn run [ctx note velocity _]
  (assert (<= note 127) "note is above the MIDI range")
  (assert (<= velocity 127) "velocity is above the MIDI range")
  (voice poly-sine
    {:freq (midi->hz note)
     :amp (/ velocity 127)}))
