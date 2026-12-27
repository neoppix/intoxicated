// The server list the client opens in place of Roblox's web page for it.
//
// This window has no network access and no sign-in: the client that started it
// does the fetching. They talk in lines of JSON, one object each.
//
//   to the client    {"want":"private|friends|public","cursor":C,"ascending":B,"excludeFull":B}
//                    {"want":"faces","keys":[K...]}
//                    {"join":ID}  {"joinPrivate":ID}
//   from the client  {"list":"private|friends|public","servers":[...],"next":C,"error":TEXT}
//                    {"face":K,"image":BASE64}
//                    {"close":true}
//
// A server is {"id","playing","max","faces":[K...]}, a private one also has
// "name" and "canJoin".

#include "servers.h"

#include <QApplication>
#include <QFontDatabase>
#include <QHash>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QMenu>
#include <QMouseEvent>
#include <QPainter>
#include <QPainterPath>
#include <QScrollArea>
#include <QScrollBar>
#include <QSet>
#include <QSocketNotifier>
#include <QVBoxLayout>

#include <functional>

#include <fcntl.h>
#include <unistd.h>

namespace intox {
namespace {

// Measured from the page on roblox.com, light, and from the app, dark.
struct Theme {
    QColor page, panel, text, muted, button, buttonText, primary, primaryText, circle, border, bar;
};
const Theme kLight{QColor("#f9f7f7"), QColor("#f2f0f1"), QColor("#222126"), QColor("#66656d"),
                   QColor("#d7d6dc"), QColor("#222126"), QColor("#b8c3f2"), QColor("#1b2559"),
                   QColor("#e3e1e4"), QColor("#9d9da8"), QColor("#f2f0f1")};
const Theme kDark{QColor("#121215"), QColor("#27282f"), QColor("#f7f7f8"), QColor("#bcbec8"),
                  QColor("#3c3f49"), QColor("#f7f7f8"), QColor("#335fff"), QColor("#ffffff"),
                  QColor("#747990"), QColor("#747990"), QColor("#191a1f")};

constexpr int kPerPage = 12;
constexpr int kPanelWidth = 1000;
constexpr int kMargin = 31;
constexpr int kHeader = 48;

struct Server {
    QString id, name;
    int playing = 0;
    int max = 0;
    bool canJoin = true;
    QStringList faces;
};

struct List {
    QList<Server> servers;
    QString next, error;
    bool loading = true;
};

struct Hit {
    QRectF area;
    std::function<void()> act;
};

QString shortId(const QString &id) {
    // "ID: ca86-494d": the end of the first group and the second.
    const QStringList groups = id.split(QLatin1Char('-'));
    return groups.size() < 3 ? id.left(9) : groups[0].right(4) + QLatin1Char('-') + groups[1];
}

class ServerList : public QWidget {
  public:
    ServerList(const Theme &theme, const QString &family) : m_theme(theme), m_family(family) {
        setMouseTracking(true);
    }

    std::function<void(const QJsonObject &)> send;

    void start() {
        refresh(QStringLiteral("private"));
        refresh(QStringLiteral("friends"));
        refresh(QStringLiteral("public"));
    }

    void receive(const QJsonObject &o) {
        if (o.contains(QLatin1String("face"))) {
            QPixmap face;
            if (face.loadFromData(QByteArray::fromBase64(o.value(QLatin1String("image")).toString().toLatin1())))
                m_faces.insert(o.value(QLatin1String("face")).toString(), face);
            update();
            return;
        }
        const QString which = o.value(QLatin1String("list")).toString();
        if (!m_lists.contains(which))
            return;
        List &list = m_lists[which];
        list.loading = false;
        list.next = o.value(QLatin1String("next")).toString();
        list.error = o.value(QLatin1String("error")).toString();
        for (const QJsonValue &v : o.value(QLatin1String("servers")).toArray()) {
            const QJsonObject s = v.toObject();
            Server server;
            server.id = s.value(QLatin1String("id")).toString();
            server.name = s.value(QLatin1String("name")).toString();
            server.playing = s.value(QLatin1String("playing")).toInt();
            server.max = s.value(QLatin1String("max")).toInt();
            server.canJoin = s.value(QLatin1String("canJoin")).toBool(true);
            for (const QJsonValue &f : s.value(QLatin1String("faces")).toArray())
                server.faces.append(f.toString());
            if (!server.id.isEmpty())
                list.servers.append(server);
        }
        if (which == QLatin1String("public") && m_wantedPage >= 0) {
            m_page = qMin(m_wantedPage, pages() - 1);
            m_wantedPage = -1;
        }
        relayout();
    }

  protected:
    void paintEvent(QPaintEvent *) override {
        QPainter p(this);
        p.setRenderHints(QPainter::Antialiasing | QPainter::SmoothPixmapTransform);
        m_hits.clear();
        draw(&p);
    }
    void resizeEvent(QResizeEvent *) override { relayout(); }
    void mouseMoveEvent(QMouseEvent *e) override {
        m_mouse = e->position();
        setCursor(hitAt(m_mouse) ? Qt::PointingHandCursor : Qt::ArrowCursor);
        update();
    }
    void leaveEvent(QEvent *) override {
        m_mouse = QPointF(-1, -1);
        update();
    }
    void mouseReleaseEvent(QMouseEvent *e) override {
        if (e->button() != Qt::LeftButton)
            return;
        if (const Hit *hit = hitAt(e->position())) {
            const auto act = hit->act;
            act();
            update();
        }
    }

  private:
    const Hit *hitAt(const QPointF &at) const {
        for (const Hit &h : m_hits)
            if (h.area.contains(at))
                return &h;
        return nullptr;
    }

    int columns() const { return qBound(1, (panelWidth() - 2 * kMargin + 42) / 235, 4); }
    int panelWidth() const { return qMin(width(), kPanelWidth); }
    int pages() const { return qMax(1, int((m_lists[QStringLiteral("public")].servers.size() + kPerPage - 1) / kPerPage)); }

    void refresh(const QString &which) {
        m_lists[which] = List();
        if (which == QLatin1String("public"))
            m_page = 0;
        want(which);
        relayout();
    }

    void want(const QString &which) {
        List &list = m_lists[which];
        list.loading = true;
        QJsonObject o{{"want", which}, {"cursor", list.next}};
        if (which == QLatin1String("public")) {
            o.insert(QStringLiteral("ascending"), m_ascending);
            o.insert(QStringLiteral("excludeFull"), m_excludeFull);
        }
        if (send)
            send(o);
    }

    void goTo(int page) {
        List &list = m_lists[QStringLiteral("public")];
        if (page < 0 || list.loading)
            return;
        if (page < pages()) {
            m_page = page;
        } else if (!list.next.isEmpty()) {
            m_wantedPage = page;
            want(QStringLiteral("public"));
        }
        relayout();
    }

    void relayout() {
        m_hits.clear();
        setMinimumHeight(int(draw(nullptr)));
        update();
    }

    QFont font(double px, int weight = QFont::Normal) const {
        QFont f(m_family);
        f.setPixelSize(qRound(px));
        f.setWeight(QFont::Weight(weight));
        return f;
    }

    void text(QPainter *p, const QRectF &r, const QString &s, const QFont &f, const QColor &c,
              int align = Qt::AlignLeft | Qt::AlignVCenter) const {
        if (!p)
            return;
        p->setFont(f);
        p->setPen(c);
        p->drawText(r, align | Qt::TextSingleLine, QFontMetricsF(f).elidedText(s, Qt::ElideRight, r.width() + 1));
    }

    void button(QPainter *p, const QRectF &r, const QString &label, const QColor &fill, const QColor &ink,
                double radius, bool enabled, std::function<void()> act) {
        if (p) {
            const bool over = enabled && r.contains(m_mouse);
            p->setPen(Qt::NoPen);
            p->setOpacity(enabled ? 1 : 0.5);
            p->setBrush(over ? fill.darker(108) : fill);
            p->drawRoundedRect(r, radius, radius);
            text(p, r, label, font(12, QFont::DemiBold), ink, Qt::AlignCenter);
            p->setOpacity(1);
        }
        if (enabled)
            m_hits.append({r, std::move(act)});
    }

    void face(QPainter *p, const QRectF &r, const QString &key) {
        if (!p)
            return;
        p->setPen(Qt::NoPen);
        p->setBrush(m_theme.button);
        p->drawEllipse(r);
        const auto it = m_faces.constFind(key);
        if (it != m_faces.constEnd()) {
            p->save();
            QPainterPath round;
            round.addEllipse(r);
            p->setClipPath(round);
            p->drawPixmap(r, *it, it->rect());
            p->restore();
        } else if (!key.isEmpty() && !m_asked.contains(key)) {
            m_asked.insert(key);
            m_missing.append(key);
        }
    }

    void refreshLink(QPainter *p, double right, double y, const QString &which) {
        const QRectF r(right - 90, y, 90, 24);
        if (p) {
            text(p, QRectF(r.left(), r.top(), 62, 24), QStringLiteral("Refresh"), font(16), m_theme.text,
                 Qt::AlignRight | Qt::AlignVCenter);
            const QRectF ring(r.right() - 15, r.top() + 5, 13, 13);
            p->setBrush(Qt::NoBrush);
            p->setPen(QPen(m_theme.text, 1.6));
            p->drawArc(ring, 20 * 16, 140 * 16);
            p->drawArc(ring, 200 * 16, 140 * 16);
            p->setPen(Qt::NoPen);
            p->setBrush(m_theme.text);
            const QPointF a(ring.right() + 1, ring.top() + 1), b(ring.left() - 1, ring.bottom() - 1);
            p->drawPolygon(QPolygonF({a, a + QPointF(0, 6), a + QPointF(-6, 5)}));
            p->drawPolygon(QPolygonF({b, b + QPointF(0, -6), b + QPointF(6, -5)}));
        }
        m_hits.append({r, [this, which] { refresh(which); }});
    }

    /// Draw everything, or with no painter only measure. Returns the height.
    double draw(QPainter *p) {
        m_missing.clear();
        const double panel = panelWidth();
        const double left = (width() - panel) / 2;
        const double x = left + kMargin, right = left + panel - kMargin;
        if (p) {
            p->fillRect(rect(), m_theme.page);
            p->fillRect(QRectF(left, 0, panel, height()), m_theme.panel);
        }
        double y = 14;

        // Private servers: a list.
        const List &priv = m_lists[QStringLiteral("private")];
        text(p, QRectF(x, y, right - x, 26), QStringLiteral("Your private servers"), font(20, QFont::Bold), m_theme.text);
        y += 28;
        text(p, QRectF(x, y, right - x, 20), QStringLiteral("Play in your own space, solo or with people you invite"),
             font(14), m_theme.muted);
        y += 32;
        for (const Server &s : priv.servers) {
            face(p, QRectF(x, y + 8, 40, 40), s.faces.value(0));
            text(p, QRectF(x + 52, y + 8, right - x - 270, 20), s.name, font(14, QFont::DemiBold), m_theme.text);
            text(p, QRectF(x + 52, y + 28, right - x - 270, 20), count(s), font(14), m_theme.muted);
            button(p, QRectF(right - 200, y + 12, 200, 32), QStringLiteral("Join"), m_theme.primary, m_theme.primaryText, 8,
                   s.canJoin, [this, id = s.id] { join(QStringLiteral("joinPrivate"), id); });
            y += 64;
        }
        if (priv.servers.isEmpty())
            y = note(p, x, right, y, priv);
        else if (!priv.next.isEmpty()) {
            button(p, QRectF(x, y + 8, 76, 32), QStringLiteral("Load More"), m_theme.button, m_theme.buttonText, 6,
                   !priv.loading, [this] { want(QStringLiteral("private")); });
            y += 48;
        }

        // Friends: the same cards as below, all of them.
        y += 32;
        text(p, QRectF(x, y, right - x - 100, 26), QStringLiteral("Servers My Friends Are In"), font(20, QFont::Bold),
             m_theme.text);
        refreshLink(p, right, y + 1, QStringLiteral("friends"));
        y += 34;
        const List &friends = m_lists[QStringLiteral("friends")];
        y = friends.servers.isEmpty() ? note(p, x, right, y, friends) : cards(p, x, y, friends.servers, 0, int(friends.servers.size()));

        // Everyone else: twelve to a page.
        y += 14;
        const List &open = m_lists[QStringLiteral("public")];
        text(p, QRectF(x, y, right - x - 100, 26), QStringLiteral("Other Servers"), font(20, QFont::Bold), m_theme.text);
        refreshLink(p, right, y + 1, QStringLiteral("public"));
        y += 31;
        const QString by = QStringLiteral("Number of Players");
        const double byWidth = QFontMetricsF(font(16)).horizontalAdvance(by);
        text(p, QRectF(x, y, byWidth + 2, 36), by, font(16), m_theme.muted);
        const QRectF box(x + byWidth + 10, y, 142, 36);
        const QString order = m_ascending ? QStringLiteral("Ascending") : QStringLiteral("Descending");
        const QRectF tick(box.right() + 13, y + 10, 16, 16);
        const QString hide = QStringLiteral("Exclude Full Servers");
        const QRectF hideText(tick.right() + 5, y, QFontMetricsF(font(16)).horizontalAdvance(hide) + 2, 36);
        if (p) {
            p->setBrush(Qt::NoBrush);
            p->setPen(QPen(m_theme.border, 1.5));
            p->drawRoundedRect(box.adjusted(1, 1, -1, -1), 8, 8);
            text(p, box.adjusted(11, 0, -28, 0), order, font(16), m_theme.muted);
            chevron(p, QPointF(box.right() - 19, box.center().y()), 0, m_theme.muted);
            p->setPen(QPen(m_theme.text, 1.5));
            p->setBrush(m_excludeFull ? QBrush(m_theme.text) : QBrush(Qt::NoBrush));
            p->drawRoundedRect(tick.adjusted(1, 1, -1, -1), 2, 2);
            if (m_excludeFull) {
                p->setPen(QPen(m_theme.panel, 2, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
                p->drawPolyline(QPolygonF({tick.topLeft() + QPointF(4, 8), tick.topLeft() + QPointF(7, 11),
                                           tick.topLeft() + QPointF(12, 5)}));
            }
            text(p, hideText, hide, font(16), m_theme.muted);
        }
        m_hits.append({box, [this, box] { chooseOrder(box); }});
        m_hits.append({tick.united(hideText), [this] {
                           m_excludeFull = !m_excludeFull;
                           refresh(QStringLiteral("public"));
                       }});
        y += 64;
        if (open.servers.isEmpty()) {
            y = note(p, x, right, y - 20, open);
        } else {
            y = cards(p, x, y, open.servers, m_page * kPerPage, kPerPage);
            y = pager(p, (x + right) / 2, y, open);
        }

        if (p && !m_missing.isEmpty() && send)
            send(QJsonObject{{"want", "faces"}, {"keys", QJsonArray::fromStringList(m_missing)}});
        return y + 24;
    }

    static QString count(const Server &s) { return QStringLiteral("%1 of %2 people max").arg(s.playing).arg(s.max); }

    double note(QPainter *p, double x, double right, double y, const List &list) const {
        const QString what = list.loading              ? QStringLiteral("Loading...")
                             : !list.error.isEmpty() ? list.error
                                                       : QStringLiteral("No Servers Found.");
        text(p, QRectF(x, y, right - x, 24), what, font(16), m_theme.muted, Qt::AlignCenter);
        return y + 34;
    }

    double cards(QPainter *p, double x, double y, const QList<Server> &all, int first, int count) {
        const int across = columns();
        const int end = qMin(int(all.size()), first + count);
        for (int i = first; i < end; ++i) {
            const Server &s = all[i];
            const int n = i - first;
            const double cx = x + 21 + (n % across) * 234.7, cy = y + (n / across) * 253;
            // Five players, then how many more; with six, all of them.
            const int shown = s.playing > 6 ? 5 : s.playing;
            for (int f = 0; f < qMin(shown, 6); ++f)
                face(p, QRectF(cx + (f % 3) * 66, cy + (f / 3) * 66, 60, 60), s.faces.value(f));
            if (s.playing > 6 && p) {
                const QRectF more(cx + 132, cy + 66, 60, 60);
                p->setPen(Qt::NoPen);
                p->setBrush(m_theme.circle);
                p->drawEllipse(more);
                text(p, more, QStringLiteral("+%1").arg(s.playing - 5), font(14, QFont::Medium), m_theme.text, Qt::AlignCenter);
            }
            text(p, QRectF(cx, cy + 138, 193, 22), ServerList::count(s), font(16), m_theme.muted);
            button(p, QRectF(cx, cy + 170, 193, 22), QStringLiteral("Join"), m_theme.button, m_theme.buttonText, 6, true,
                   [this, id = s.id] { join(QStringLiteral("join"), id); });
            text(p, QRectF(cx, cy + 197, 193, 14), QStringLiteral("ID: ") + shortId(s.id), font(10), m_theme.text);
        }
        return y + ((end - first + across - 1) / across) * 253;
    }

    void chevron(QPainter *p, QPointF c, double turn, const QColor &ink, bool stop = false) const {
        p->save();
        p->translate(c);
        p->rotate(turn);
        p->setBrush(Qt::NoBrush);
        p->setPen(QPen(ink, 1.5, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
        p->drawPolyline(QPolygonF({QPointF(-5, -3), QPointF(0, 3), QPointF(5, -3)}));
        if (stop)
            p->drawLine(QPointF(-6, 5), QPointF(6, 5));
        p->restore();
    }

    double pager(QPainter *p, double middle, double y, const List &list) {
        const bool more = !list.next.isEmpty();
        const int last = pages() - 1;
        const auto arrow = [&](double at, double turn, bool stop, bool on, int page) {
            const QRectF r(middle + at - 13, y - 13, 26, 26);
            if (p)
                chevron(p, r.center(), turn, on ? m_theme.text : m_theme.border, stop);
            if (on)
                m_hits.append({r, [this, page] { goTo(page); }});
        };
        arrow(-116, 90, true, m_page > 0, 0);
        arrow(-82, 90, false, m_page > 0, m_page - 1);
        text(p, QRectF(middle - 60, y - 13, 40, 26), QStringLiteral("Page"), font(16), m_theme.text);
        const QRectF box(middle - 17, y - 12, 32, 24);
        if (p) {
            p->setPen(QPen(m_theme.border, 1));
            p->setBrush(m_theme.page);
            p->drawRoundedRect(box, 3, 3);
        }
        text(p, box, QString::number(m_page + 1), font(16), m_theme.text, Qt::AlignCenter);
        text(p, QRectF(middle + 22, y - 13, 60, 26), QStringLiteral("of %1%2").arg(pages()).arg(more ? "+" : ""), font(16),
             m_theme.text);
        arrow(82, -90, false, m_page < last || more, m_page + 1);
        arrow(116, -90, true, m_page < last, last);
        return y + 26;
    }

    void chooseOrder(const QRectF &box) {
        QMenu menu(this);
        menu.setFont(font(16));
        QAction *down = menu.addAction(QStringLiteral("Descending"));
        QAction *up = menu.addAction(QStringLiteral("Ascending"));
        QAction *picked = menu.exec(mapToGlobal(box.bottomLeft().toPoint()));
        if ((picked == down && m_ascending) || (picked == up && !m_ascending)) {
            m_ascending = picked == up;
            refresh(QStringLiteral("public"));
        }
    }

    void join(const QString &how, const QString &id) {
        if (send)
            send(QJsonObject{{how, id}});
    }

    Theme m_theme;
    QString m_family;
    QHash<QString, List> m_lists{{QStringLiteral("private"), {}}, {QStringLiteral("friends"), {}}, {QStringLiteral("public"), {}}};
    QHash<QString, QPixmap> m_faces;
    QSet<QString> m_asked;
    QStringList m_missing;
    QList<Hit> m_hits;
    QPointF m_mouse{-1, -1};
    int m_page = 0;
    int m_wantedPage = -1;
    bool m_ascending = false;
    bool m_excludeFull = false;
};

// The bar over the list, as in the app: a back arrow and the title.
class Bar : public QWidget {
  public:
    Bar(const Theme &theme, const QString &family) : m_theme(theme), m_family(family) { setFixedHeight(kHeader); }

  protected:
    void paintEvent(QPaintEvent *) override {
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.fillRect(rect(), m_theme.bar);
        p.setPen(QPen(m_theme.text, 2, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
        p.drawPolyline(QPolygonF({QPointF(27, 16), QPointF(19, 24), QPointF(27, 32)}));
        QFont f(m_family);
        f.setPixelSize(20);
        f.setWeight(QFont::Bold);
        p.setFont(f);
        p.drawText(rect(), Qt::AlignCenter, QStringLiteral("Servers"));
    }
    void mouseReleaseEvent(QMouseEvent *e) override {
        if (e->position().x() < kHeader)
            window()->close();
    }

  private:
    Theme m_theme;
    QString m_family;
};

// Roblox's own font, from the Roblox files the client already downloaded.
QString loadFont(const QString &dir) {
    QString family;
    for (const char *weight : {"Regular", "Medium", "SemiBold", "Bold"}) {
        const int id = QFontDatabase::addApplicationFont(QStringLiteral("%1/BuilderSans-%2.otf").arg(dir, QLatin1String(weight)));
        if (id >= 0 && family.isEmpty())
            family = QFontDatabase::applicationFontFamilies(id).value(0);
    }
    return family.isEmpty() ? QApplication::font().family() : family;
}

} // namespace

int runServers(int argc, char **argv) {
    QApplication app(argc, argv);
    QCoreApplication::setApplicationName(QStringLiteral("intoxicated-servers"));
    const QStringList args = app.arguments();
    const auto option = [&](const char *name) {
        const int at = int(args.indexOf(QLatin1String(name)));
        return at > 0 ? args.value(at + 1) : QString();
    };
    const Theme &theme = args.contains(QLatin1String("--dark")) ? kDark : kLight;
    const QString family = loadFont(option("--fonts"));

    QWidget window;
    window.setWindowTitle(QStringLiteral("Servers"));
    QPalette palette;
    palette.setColor(QPalette::Window, theme.page);
    window.setPalette(palette);
    auto *v = new QVBoxLayout(&window);
    v->setContentsMargins(0, 0, 0, 0);
    v->setSpacing(0);
    v->addWidget(new Bar(theme, family));
    auto *scroll = new QScrollArea;
    scroll->setFrameShape(QFrame::NoFrame);
    scroll->setWidgetResizable(true);
    scroll->setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    scroll->verticalScrollBar()->setStyleSheet(
        QStringLiteral("QScrollBar:vertical { background: %1; width: 10px; margin: 0; }"
                       "QScrollBar::handle:vertical { background: %2; border-radius: 5px; min-height: 40px; }"
                       "QScrollBar::add-line:vertical, QScrollBar::sub-line:vertical { height: 0; }"
                       "QScrollBar::add-page:vertical, QScrollBar::sub-page:vertical { background: none; }")
            .arg(theme.page.name(), theme.border.name()));
    auto *list = new ServerList(theme, family);
    scroll->setWidget(list);
    scroll->verticalScrollBar()->setSingleStep(40);
    v->addWidget(scroll, 1);

    list->send = [](const QJsonObject &o) {
        const QByteArray line = QJsonDocument(o).toJson(QJsonDocument::Compact) + '\n';
        for (qsizetype at = 0; at < line.size();) {
            const ssize_t n = ::write(STDOUT_FILENO, line.constData() + at, size_t(line.size() - at));
            if (n <= 0)
                return;
            at += n;
        }
    };
    QByteArray pending;
    ::fcntl(STDIN_FILENO, F_SETFL, ::fcntl(STDIN_FILENO, F_GETFL) | O_NONBLOCK);
    QSocketNotifier input(STDIN_FILENO, QSocketNotifier::Read);
    QObject::connect(&input, &QSocketNotifier::activated, &window, [&] {
        char buf[65536];
        const ssize_t n = ::read(STDIN_FILENO, buf, sizeof buf);
        if (n == 0) {
            // The client is gone.
            window.close();
            return;
        }
        if (n < 0)
            return;
        pending.append(buf, n);
        for (qsizetype end; (end = pending.indexOf('\n')) >= 0; pending.remove(0, end + 1)) {
            const QJsonObject o = QJsonDocument::fromJson(pending.left(end)).object();
            if (o.value(QLatin1String("close")).toBool())
                window.close();
            else
                list->receive(o);
        }
    });

    const QStringList wh = option("--size").split(QLatin1Char('x'));
    window.resize(wh.size() == 2 ? QSize(wh[0].toInt(), wh[1].toInt()) : QSize(1060, 860));
    window.show();
    list->start();
    return app.exec();
}

} // namespace intox
