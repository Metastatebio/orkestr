"""The notice wording of the Core route, over the pinned Python adapter.

The Legacy adapter keeps its own texts. The fixture generators call `apply`
before they run the adapter, so the fixtures hold what Core writes: no notice
shows a reason code, and an interrupted task says what may still follow.
"""

TEMPLATES = {
    "failure_owner": {
        "en": "A technical problem kept this message from being processed%(cause)s. It is not retried "
              "automatically. The operator was alerted; resend it if it is urgent.",
        "tr": "Teknik bir sorun nedeniyle bu mesaj işlenemedi%(cause)s. Otomatik olarak yeniden denenmeyecek. "
              "Operatöre bildirildi; acilse tekrar gönder.",
        "de": "Wegen eines technischen Problems wurde diese Nachricht nicht verarbeitet%(cause)s. Sie wird "
              "nicht automatisch wiederholt. Der Betreiber wurde benachrichtigt; sende sie erneut, falls es "
              "dringend ist.",
    },
    "interrupted_owner": {
        "en": "The task was interrupted before it finished%(cause)s. It is not restarted automatically, because "
              "part of the work may already be done. If a step was still running, an answer about it may still "
              "follow here. Write \"try again\" to run the task again.",
        "tr": "Görev bitmeden yarıda kesildi%(cause)s. İşin bir kısmı zaten yapılmış olabileceği için otomatik "
              "olarak yeniden başlatılmıyor. Hâlâ çalışan bir adım varsa, onunla ilgili yanıt buraya yine de "
              "gelebilir. Görevi yeniden çalıştırmak için \"tekrar dene\" yaz.",
        "de": "Die Aufgabe wurde vor dem Abschluss unterbrochen%(cause)s. Sie wird nicht automatisch neu "
              "gestartet, weil ein Teil womöglich schon erledigt ist. Falls ein Schritt noch lief, kann hier "
              "noch eine Antwort dazu folgen. Schreib \"nochmal versuchen\", um die Aufgabe erneut auszuführen.",
    },
    "timer_interrupted": {
        "en": "\u23f0 %(label)s was interrupted before it finished%(cause)s. It may already have done part of its "
              "work, so it is not retried automatically. Its later scheduled runs are not affected; the "
              "operator was alerted.",
        "tr": "\u23f0 %(label)s bitmeden yarıda kesildi%(cause)s. İşinin bir kısmını zaten yapmış olabilir, bu "
              "yüzden otomatik olarak yeniden denenmiyor. Sonraki planlı çalışmalar etkilenmez; operatöre "
              "bildirildi.",
        "de": "\u23f0 %(label)s wurde vor dem Abschluss unterbrochen%(cause)s. Er hat womöglich schon einen Teil "
              "erledigt, deshalb wird er nicht automatisch wiederholt. Spätere geplante Läufe sind nicht "
              "betroffen; der Betreiber wurde benachrichtigt.",
    },
    "timer_failure": {
        "en": "\u23f0 %(label)s failed%(cause)s and produced no result this time. Its later scheduled runs are not "
              "affected; the operator was alerted.",
        "tr": "\u23f0 %(label)s başarısız oldu%(cause)s ve bu sefer sonuç üretmedi. Sonraki planlı çalışmalar "
              "etkilenmez; operatöre bildirildi.",
        "de": "\u23f0 %(label)s ist fehlgeschlagen%(cause)s und hat diesmal kein Ergebnis geliefert. Spätere "
              "geplante Läufe sind nicht betroffen; der Betreiber wurde benachrichtigt.",
    },
    "activity_missing": {
        "en": "I cannot confirm that this task is still running (%(minutes)d minutes so far). The result is "
              "still pending, and the operator was alerted.",
        "tr": "Bu görevin hâlâ çalıştığını doğrulayamıyorum (şu ana kadar %(minutes)d dakika). Sonuç hâlâ "
              "bekleniyor; operatöre bildirildi.",
        "de": "Ich kann nicht bestätigen, dass diese Aufgabe noch läuft (bisher %(minutes)d Minuten). Das "
              "Ergebnis steht noch aus; der Betreiber wurde benachrichtigt.",
    },
}


def apply():
    """Put the Core wording into the loaded adapter modules."""
    from v2.compat.v1_runtime import failure_cause, notices

    assert set(TEMPLATES) <= set(notices.TEMPLATES)
    notices.TEMPLATES.update(TEMPLATES)
    render = notices.render

    def core_render(lang, key, **values):
        # The adapter hands over a `reason`; Core shows a plain clause or nothing.
        if key in TEMPLATES and "reason" in values:
            values["cause"] = values.pop("reason")
        return render(lang, key, **values)

    def cause_clause(data, reason, lang):
        known = failure_cause.cause(data, reason)
        return " (%s)" % render(lang, "reason_model_capacity") if known else ""

    notices.render = core_render
    failure_cause.owner_reason = cause_clause
