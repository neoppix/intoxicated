// The server list the client opens in place of Roblox's web page for it.
//
// This window has no network access and no sign-in: the client that started it
// does the fetching. They talk in lines of JSON, one object each.
//
//   to the client    {"want":"private|friends|public","cursor":C,"ascending":B,"excludeFull":B}
//                    {"want":"faces","keys":[K...]}
//                    {"join":ID}  {"joinPrivate":ID}
//                    {"want":"settings","id":ID}  {"want":"people","text":T}
//                    {"change":ID, and one of "name":TEXT, "active":B, "friends":B, "newLink":true,
//                     "add":[PERSON...]}
//   from the client  {"list":"private|friends|public","servers":[...],"next":C,"error":TEXT}
//                    {"face":K,"image":BASE64}
//                    {"settings":ID,"name","experience","price","active","friends",
//                     "members":[NAME...],"link","icon":BASE64}, or with "error":TEXT;
//                     the answer to "want" and to every "change"
//                    {"people":T,"found":[{"id","name","face"}...],"error":TEXT}
//                    {"close":true}
//
// A server is {"id","playing","max","faces":[K...]}, a private one also has
// "name", "canJoin" and "mine".

#include "servers.h"

#include <QApplication>
#include <QClipboard>
#include <QFontDatabase>
#include <QHash>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QKeyEvent>
#include <QLineEdit>
#include <QMenu>
#include <QMessageBox>
#include <QMouseEvent>
#include <QPainter>
#include <QPainterPath>
#include <QScrollArea>
#include <QScrollBar>
#include <QSet>
#include <QSocketNotifier>
#include <QStackedWidget>
#include <QTimer>
#include <QVBoxLayout>
#include <QWheelEvent>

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
    bool mine = false;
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

void drawPencil(QPainter *p, QPointF c, double k, const QColor &ink) {
    p->save();
    p->translate(c);
    p->rotate(45);
    p->scale(k, k);
    p->setPen(Qt::NoPen);
    p->setBrush(ink);
    p->drawRect(QRectF(-3, -10, 6, 3));
    p->drawPolygon(QPolygonF({QPointF(-3, -6), QPointF(3, -6), QPointF(3, 5), QPointF(0, 10), QPointF(-3, 5)}));
    p->restore();
}

// What both pages share: the look, and areas that can be clicked.
class Page : public QWidget {
  public:
    Page(const Theme &theme, const QString &family) : m_theme(theme), m_family(family) { setMouseTracking(true); }

    std::function<void(const QJsonObject &)> send;

  protected:
    /// Draw everything, or with no painter only measure. Returns the height.
    virtual double draw(QPainter *p) = 0;

    void relayout() {
        m_hits.clear();
        setMinimumHeight(int(draw(nullptr)));
        update();
    }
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

    const Hit *hitAt(const QPointF &at) const {
        for (const Hit &h : m_hits)
            if (h.area.contains(at))
                return &h;
        return nullptr;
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
                double radius, bool enabled, std::function<void()> act, double px = 12) {
        if (p) {
            const bool over = enabled && r.contains(m_mouse);
            p->setPen(Qt::NoPen);
            p->setOpacity(enabled ? 1 : 0.5);
            p->setBrush(over ? fill.darker(108) : fill);
            p->drawRoundedRect(r, radius, radius);
            text(p, r, label, font(px, QFont::DemiBold), ink, Qt::AlignCenter);
            p->setOpacity(1);
        }
        if (enabled)
            m_hits.append({r, std::move(act)});
    }

    void say(const QJsonObject &o) const {
        if (send)
            send(o);
    }

    Theme m_theme;
    QString m_family;
    QList<Hit> m_hits;
    QPointF m_mouse{-1, -1};
};

class ServerList : public Page {
  public:
    using Page::Page;

    /// The pencil of a private server was clicked.
    std::function<void(const QString &)> configure;

    void start() {
        refresh(QStringLiteral("private"));
        refresh(QStringLiteral("friends"));
        refresh(QStringLiteral("public"));
    }

    QPixmap faceOf(const QString &key) const { return m_faces.value(key); }
    void refreshPrivate() { refresh(QStringLiteral("private")); }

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
            server.mine = s.value(QLatin1String("mine")).toBool();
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

  private:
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

    void pencil(QPainter *p, const QRectF &r, const QString &id) {
        if (p) {
            p->setPen(Qt::NoPen);
            p->setBrush(r.contains(m_mouse) ? m_theme.button.darker(108) : m_theme.button);
            p->drawRoundedRect(r, 6, 6);
            drawPencil(p, r.center(), 1.0, m_theme.text);
        }
        m_hits.append({r, [this, id] {
                           if (configure)
                               configure(id);
                       }});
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

    double draw(QPainter *p) override {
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
            if (s.mine)
                pencil(p, QRectF(right - 240, y + 12, 32, 32), s.id);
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

    QHash<QString, List> m_lists{{QStringLiteral("private"), {}}, {QStringLiteral("friends"), {}}, {QStringLiteral("public"), {}}};
    QHash<QString, QPixmap> m_faces;
    QSet<QString> m_asked;
    QStringList m_missing;
    int m_page = 0;
    int m_wantedPage = -1;
    bool m_ascending = false;
    bool m_excludeFull = false;
};

// "Configure Private Server". What it shows is what the client last reported:
// a switch moves when the change was accepted, not when it is clicked.
class ServerSettings : public Page {
  public:
    ServerSettings(const Theme &theme, const QString &family) : Page(theme, family), m_edit(new QLineEdit(this)) {
        m_edit->setFont(font(16));
        m_edit->setMaxLength(50);
        m_edit->setStyleSheet(QStringLiteral("QLineEdit { background: %1; color: %2; border: 1px solid %3; border-radius: 4px; }")
                                  .arg(theme.page.name(), theme.text.name(), theme.border.name()));
        m_edit->hide();
        connect(m_edit, &QLineEdit::returnPressed, this, [this] {
            const QString name = m_edit->text().trimmed();
            m_edit->hide();
            if (!name.isEmpty() && name != m_now.value(QLatin1String("name")).toString())
                change(QStringLiteral("name"), name);
        });
        connect(m_edit, &QLineEdit::editingFinished, m_edit, &QWidget::hide);
    }

    std::function<void()> back;
    std::function<void(const QString &)> addPeople;

    void open(const QString &id) {
        m_id = id;
        m_now = QJsonObject();
        m_icon = QPixmap();
        m_error.clear();
        m_edit->hide();
        m_busy = true;
        say({{"want", "settings"}, {"id", id}});
        relayout();
    }

    void receive(const QJsonObject &o) {
        if (o.value(QLatin1String("settings")).toString() != m_id)
            return;
        m_busy = false;
        m_error = o.value(QLatin1String("error")).toString();
        // A refused change leaves what was there.
        if (m_error.isEmpty()) {
            m_now = o;
            if (o.contains(QLatin1String("icon")))
                m_icon.loadFromData(QByteArray::fromBase64(o.value(QLatin1String("icon")).toString().toLatin1()));
        }
        relayout();
    }

  private:
    void change(const QString &what, const QJsonValue &to) {
        m_busy = true;
        m_error.clear();
        say({{"change", m_id}, {what, to}});
        relayout();
    }

    bool sure(const QString &title, const QString &what) {
        return QMessageBox::question(this, title, what, QMessageBox::Yes | QMessageBox::Cancel, QMessageBox::Cancel) == QMessageBox::Yes;
    }

    void card(QPainter *p, const QRectF &r) const {
        if (!p)
            return;
        p->setPen(QPen(m_theme.button, 1));
        p->setBrush(m_theme.panel);
        p->drawRoundedRect(r.adjusted(.5, .5, -.5, -.5), 8, 8);
    }

    void line(QPainter *p, double x, double right, double y) const {
        if (p)
            p->fillRect(QRectF(x, y, right - x, 1), m_theme.button);
    }

    void toggle(QPainter *p, const QRectF &r, bool on, std::function<void()> act) {
        if (p) {
            p->setOpacity(m_busy ? 0.5 : 1);
            p->setPen(Qt::NoPen);
            p->setBrush(on ? m_theme.text : m_theme.border);
            p->drawRoundedRect(r, r.height() / 2, r.height() / 2);
            const QRectF knob(on ? r.right() - 22 : r.left() + 2, r.top() + 2, 20, 20);
            p->setBrush(m_theme.page);
            p->drawEllipse(knob);
            if (on) {
                p->setBrush(Qt::NoBrush);
                p->setPen(QPen(m_theme.text, 1.5, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
                const QPointF c = knob.center();
                p->drawPolyline(QPolygonF({c + QPointF(-4, 0), c + QPointF(-1, 3), c + QPointF(4, -3)}));
            }
            p->setOpacity(1);
        }
        if (!m_busy)
            m_hits.append({r, std::move(act)});
    }

    double draw(QPainter *p) override {
        if (p)
            p->fillRect(rect(), m_theme.page);
        const double w = qMin(width() - 40.0, 970.0), x = (width() - w) / 2, right = x + w;
        text(p, QRectF(x, 30, w - 180, 26), QStringLiteral("Configure Private Server"), font(20, QFont::Bold), m_theme.text);
        const QRectF away(right - 170, 31, 170, 24);
        text(p, away, QStringLiteral("Back to Private Servers \u2192"), font(14), m_theme.muted, Qt::AlignRight | Qt::AlignVCenter);
        m_hits.append({away, [this] {
                           if (back)
                               back();
                       }});
        if (m_now.isEmpty()) {
            text(p, QRectF(x, 90, w, 24), m_error.isEmpty() ? QStringLiteral("Loading...") : m_error, font(16), m_theme.muted,
                 Qt::AlignCenter);
            return 140;
        }

        const QRectF icon(x, 80, 256, 256);
        if (p) {
            QPainterPath round;
            round.addRoundedRect(icon, 8, 8);
            p->fillPath(round, m_theme.button);
            if (!m_icon.isNull()) {
                p->save();
                p->setClipPath(round);
                p->drawPixmap(icon, m_icon, m_icon.rect());
                p->restore();
            }
        }
        const bool wide = w >= 640;
        const double rx = wide ? x + 272 : x;
        double y = wide ? 80 : 352;
        const auto row = [&](const QString &label, const QString &value, bool last) {
            text(p, QRectF(rx, y, 155, 33), label, font(16), m_theme.muted);
            text(p, QRectF(rx + 159, y, right - rx - 200, 33), value, font(16), m_theme.text);
            if (!last)
                line(p, rx, right, y + 40);
        };
        const QString name = m_now.value(QLatin1String("name")).toString();
        row(QStringLiteral("Server Name"), name, false);
        const double nameWidth = qMin(QFontMetricsF(font(16)).horizontalAdvance(name), right - rx - 200);
        const QRectF pen(rx + 159 + nameWidth + 9, y + 4, 24, 24);
        if (p) {
            p->setBrush(Qt::NoBrush);
            p->setPen(QPen(m_theme.text, 1.6, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
            const QPointF o = pen.topLeft();
            p->drawPolyline(QPolygonF({o + QPointF(12, 5), o + QPointF(4, 5), o + QPointF(4, 21), o + QPointF(20, 21), o + QPointF(20, 13)}));
            drawPencil(p, pen.center() + QPointF(2.5, -1.5), 0.8, m_theme.text);
        }
        if (!m_busy)
            m_hits.append({pen, [this, name, at = QRect(int(rx + 155), int(y), int(right - rx - 159), 32)] {
                               m_edit->setGeometry(at);
                               m_edit->setText(name);
                               m_edit->show();
                               m_edit->setFocus();
                               m_edit->selectAll();
                           }});
        y += 44;
        row(QStringLiteral("Experience"), m_now.value(QLatin1String("experience")).toString(), false);
        y += 39;
        row(QStringLiteral("Subscription Price"), m_now.value(QLatin1String("price")).toString(), true);
        y = wide ? 348 : y + 48;
        if (!m_error.isEmpty()) {
            text(p, QRectF(x, y, w, 24), m_error, font(14), QColor("#d5443c"));
            y += 32;
        }

        const QString about = QStringLiteral(
            "Disabling this makes the private server inaccessible for you and other users that you have invited to this "
            "private server, and invalidates the current link code. You can reactivate the private server at any time.");
        const double ix = x + 17, iright = right - 17;
        const double tall = QFontMetricsF(font(16)).boundingRect(QRectF(0, 0, iright - ix, 1000), Qt::TextWordWrap, about).height();
        card(p, QRectF(x, y, w, 68 + tall));
        text(p, QRectF(ix, y + 17, w - 100, 24), QStringLiteral("Allow Joining"), font(16, QFont::Bold), m_theme.text);
        const bool active = m_now.value(QLatin1String("active")).toBool();
        toggle(p, QRectF(iright - 40, y + 17, 40, 24), active, [this, active] {
            if (!active || sure(QStringLiteral("Allow Joining"), QStringLiteral("Turn joining off? The current link stops working for everyone who has it.")))
                change(QStringLiteral("active"), !active);
        });
        if (p) {
            p->setFont(font(16));
            p->setPen(m_theme.muted);
            p->drawText(QRectF(ix, y + 53, iright - ix, tall + 4), Qt::TextWordWrap, about);
        }
        y += 68 + tall + 13;

        const QJsonArray members = m_now.value(QLatin1String("members")).toArray();
        const double people = members.isEmpty() ? 62 : 62 + (members.size() - 1) * 28;
        const double top = y;
        card(p, QRectF(x, top, w, 236 + people));
        text(p, QRectF(ix, y + 17, w - 100, 24), QStringLiteral("Friends Allowed"), font(16, QFont::Bold), m_theme.text);
        const bool friends = m_now.value(QLatin1String("friends")).toBool();
        toggle(p, QRectF(iright - 40, y + 17, 40, 24), friends, [this, friends] { change(QStringLiteral("friends"), !friends); });
        line(p, ix, iright, y + 53);
        text(p, QRectF(ix, y + 74, w - 160, 24), QStringLiteral("Server Members"), font(16, QFont::Bold), m_theme.text);
        big(p, QRectF(iright - 99, y + 66, 99, 40), QStringLiteral("Add People"), [this] {
            if (addPeople)
                addPeople(m_id);
        });
        y += 125;
        if (members.isEmpty())
            text(p, QRectF(ix, y, 200, 24), QStringLiteral("None"), font(16), m_theme.muted);
        for (int i = 0; i < members.size(); ++i)
            text(p, QRectF(ix, y + i * 28, w - 40, 24), members[i].toString(), font(16), m_theme.text);
        y = top + 106 + people;
        line(p, ix, iright, y);
        text(p, QRectF(ix, y + 21, w - 160, 24), QStringLiteral("Private Server Link"), font(16, QFont::Bold), m_theme.text);
        const QString link = m_now.value(QLatin1String("link")).toString();
        big(p, QRectF(iright - 85, y + 13, 85, 40), QStringLiteral("Generate"), [this, link] {
            if (link.isEmpty() || sure(QStringLiteral("Private Server Link"), QStringLiteral("Make a new link? The old one stops working.")))
                change(QStringLiteral("newLink"), true);
        });
        const QRectF box(ix, y + 65, iright - ix, 48);
        const QRectF copy(box.right() - 42, box.top() + 11, 26, 26);
        if (p) {
            p->setBrush(Qt::NoBrush);
            p->setPen(QPen(m_theme.border, 1));
            p->drawRoundedRect(box.adjusted(.5, .5, -.5, -.5), 8, 8);
            const QPointF o = copy.topLeft() + QPointF(5.5, 4);
            p->setPen(Qt::NoPen);
            p->setBrush(link.isEmpty() ? m_theme.border : m_theme.text);
            p->drawPolygon(QPolygonF({o, o + QPointF(9, 0), o + QPointF(15, 6), o + QPointF(15, 18), o + QPointF(0, 18)}));
        }
        text(p, box.adjusted(13, 0, -50, 0), m_copied ? QStringLiteral("Copied") : link.isEmpty() ? QStringLiteral("Join Experience Link...") : link,
             font(16), link.isEmpty() ? m_theme.muted : m_theme.text);
        if (!link.isEmpty())
            m_hits.append({copy, [this, link] {
                               QGuiApplication::clipboard()->setText(link);
                               m_copied = true;
                               QTimer::singleShot(1200, this, [this] {
                                   m_copied = false;
                                   update();
                               });
                           }});
        return top + 236 + people + 24;
    }

    void big(QPainter *p, const QRectF &r, const QString &label, std::function<void()> act) {
        button(p, r, label, m_theme.button, m_theme.buttonText, 8, !m_busy, std::move(act), 14);
    }

    QLineEdit *m_edit;
    QString m_id, m_error;
    QJsonObject m_now;
    QPixmap m_icon;
    bool m_busy = false;
    bool m_copied = false;
};

// "Add People", over the dimmed page. Several people can be picked; they are
// added together, and the dialog stays open with the reason when Roblox refuses.
class AddPeople : public Page {
  public:
    AddPeople(const Theme &theme, const QString &family, QWidget *window) : Page(theme, family), m_edit(new QLineEdit(this)) {
        setParent(window);
        window->installEventFilter(this);
        m_edit->setFont(font(16));
        m_edit->setFrame(false);
        m_edit->setPlaceholderText(QStringLiteral("Search for Users"));
        QPalette look = m_edit->palette();
        look.setColor(QPalette::Base, theme.panel);
        look.setColor(QPalette::Text, theme.text);
        look.setColor(QPalette::PlaceholderText, theme.muted);
        m_edit->setPalette(look);
        m_wait.setSingleShot(true);
        m_wait.setInterval(400);
        connect(&m_wait, &QTimer::timeout, this, [this] { say({{"want", "people"}, {"text", m_edit->text().trimmed()}}); });
        connect(m_edit, &QLineEdit::textChanged, this, [this] {
            m_found.clear();
            m_picked.clear();
            m_error.clear();
            m_scroll = 0;
            if (m_edit->text().trimmed().isEmpty())
                m_wait.stop();
            else
                m_wait.start();
            relayout();
        });
        connect(m_edit, &QLineEdit::returnPressed, this, [this] { add(); });
        hide();
    }

    void open(const QString &server) {
        m_server = server;
        m_busy = false;
        m_edit->clear();
        m_error.clear();
        setGeometry(parentWidget()->rect());
        show();
        raise();
        m_edit->setFocus();
        relayout();
    }

    void found(const QJsonObject &o) {
        // An answer to an older search is not what is typed now.
        if (o.value(QLatin1String("people")).toString() != m_edit->text().trimmed())
            return;
        m_found.clear();
        m_error = o.value(QLatin1String("error")).toString();
        QStringList faces;
        for (const QJsonValue &v : o.value(QLatin1String("found")).toArray()) {
            const QJsonObject who = v.toObject();
            m_found.append({who.value(QLatin1String("id")).toString(), who.value(QLatin1String("name")).toString(),
                            who.value(QLatin1String("face")).toString()});
            if (!m_faces.contains(m_found.last().face))
                faces.append(m_found.last().face);
        }
        if (!faces.isEmpty())
            say({{"want", "faces"}, {"keys", QJsonArray::fromStringList(faces)}});
        relayout();
    }

    void face(const QString &key, const QPixmap &image) {
        m_faces.insert(key, image);
        update();
    }

    /// The answer to a change. True when it belonged to this dialog and was refused.
    bool refused(const QJsonObject &o) {
        if (!isVisible() || !m_busy)
            return false;
        m_busy = false;
        m_error = o.value(QLatin1String("error")).toString();
        if (m_error.isEmpty())
            hide();
        relayout();
        return !m_error.isEmpty();
    }

  protected:
    bool eventFilter(QObject *o, QEvent *e) override {
        if (o == parent() && e->type() == QEvent::Resize)
            setGeometry(parentWidget()->rect());
        return Page::eventFilter(o, e);
    }
    void keyPressEvent(QKeyEvent *e) override {
        if (e->key() == Qt::Key_Escape)
            hide();
    }
    void wheelEvent(QWheelEvent *e) override {
        m_scroll = qBound(0.0, m_scroll - e->angleDelta().y() / 120.0 * 40, qMax(0.0, m_found.size() * 56.0 - 178));
        update();
        e->accept();
    }

  private:
    struct Person {
        QString id, name, face;
    };

    void add() {
        if (m_busy)
            return;
        if (m_picked.isEmpty()) {
            m_error = QStringLiteral("Please select at least one user to add");
        } else {
            m_busy = true;
            m_error.clear();
            say({{"change", m_server}, {"add", QJsonArray::fromStringList(m_picked)}});
        }
        relayout();
    }

    double draw(QPainter *p) override {
        const double shown = m_found.isEmpty() ? 0 : qMin(m_found.size() * 56.0 + 2, 180.0);
        const double list = shown > 0 ? shown + 12 : 0, wrong = m_error.isEmpty() ? 0 : 32;
        const double w = qMin(480.0, width() - 24.0), h = 196 + list + wrong;
        const double left = (width() - w) / 2, top = qMax(8.0, (height() - h) / 2);
        const double x = left + 21, right = left + w - 21;
        const QRectF field(x, top + 67, right - x, 48);
        m_edit->setGeometry(field.adjusted(11, 4, -11, -4).toRect());
        const QColor red("#d92d20");
        if (p) {
            p->fillRect(rect(), QColor(0, 0, 0, 120));
            p->setPen(Qt::NoPen);
            for (int i = 12; i > 0; i -= 2) {
                p->setBrush(QColor(0, 0, 0, 8));
                p->drawRoundedRect(QRectF(left - i, top - i + 8, w + 2 * i, h + 2 * i), 16 + i, 16 + i);
            }
            p->setBrush(m_theme.panel);
            p->drawRoundedRect(QRectF(left, top, w, h), 16, 16);
            p->setBrush(Qt::NoBrush);
            p->setPen(QPen(m_error.isEmpty() ? QColor("#335fff") : red, m_error.isEmpty() ? 2 : 1));
            p->drawRoundedRect(field.adjusted(1, 1, -1, -1), 8, 8);
        }
        text(p, QRectF(x, top + 25, right - x, 26), QStringLiteral("Add People"), font(20, QFont::Bold), m_theme.text);
        double y = top + 115;
        if (shown > 0) {
            const QRectF box(x, y + 12, right - x, shown);
            if (p) {
                p->setPen(QPen(m_theme.button, 1));
                p->drawRoundedRect(box.adjusted(.5, .5, -.5, -.5), 8, 8);
                p->save();
                p->setClipRect(box.adjusted(1, 1, -1, -1));
            }
            for (int i = 0; i < m_found.size(); ++i) {
                const Person &who = m_found[i];
                const QRectF row(box.left() + 1, box.top() + 1 + i * 56 - m_scroll, box.width() - 2, 56);
                const QRectF seen = row.intersected(box);
                if (seen.isEmpty())
                    continue;
                const bool picked = m_picked.contains(who.id);
                if (p) {
                    if (picked || seen.contains(m_mouse))
                        p->fillRect(row, picked ? m_theme.button : m_theme.circle);
                    const QPixmap image = m_faces.value(who.face);
                    if (!image.isNull())
                        p->drawPixmap(QRectF(row.left() + 11, row.top() + 16, 24, 24), image, image.rect());
                    p->fillRect(QRectF(row.left() + 48, row.bottom() - 1, row.width() - 60, 1), m_theme.button);
                    if (picked) {
                        p->setPen(QPen(m_theme.text, 2, Qt::SolidLine, Qt::RoundCap, Qt::RoundJoin));
                        const QPointF c(row.right() - 24, row.center().y());
                        p->drawPolyline(QPolygonF({c + QPointF(-5, 0), c + QPointF(-1, 4), c + QPointF(6, -4)}));
                    }
                }
                text(p, QRectF(row.left() + 48, row.top(), row.width() - 96, 56), who.name, font(14, QFont::Bold), m_theme.text);
                if (!m_busy)
                    m_hits.append({seen, [this, id = who.id] {
                                       if (!m_picked.removeOne(id))
                                           m_picked.append(id);
                                       m_error.clear();
                                       relayout();
                                   }});
            }
            if (p)
                p->restore();
            y += list;
        }
        if (wrong > 0) {
            text(p, QRectF(x, y + 11, right - x, 24), m_error, font(16), red);
            y += wrong;
        }
        const double half = (right - x - 8) / 2;
        button(p, QRectF(x, y + 20, half, 40), QStringLiteral("Add"), QColor("#335fff"), Qt::white, 8, !m_busy, [this] { add(); }, 14);
        button(p, QRectF(x + half + 8, y + 20, half, 40), QStringLiteral("Cancel"), m_theme.button, m_theme.buttonText, 8, true,
               [this] { hide(); }, 14);
        // It covers the window and never asks it to grow.
        return 0;
    }

    QLineEdit *m_edit;
    QTimer m_wait;
    QString m_server, m_error;
    QList<Person> m_found;
    QStringList m_picked;
    QHash<QString, QPixmap> m_faces;
    double m_scroll = 0;
    bool m_busy = false;
};

// The bar over the list, as in the app: a back arrow and the title.
class Bar : public QWidget {
  public:
    Bar(const Theme &theme, const QString &family) : m_theme(theme), m_family(family) { setFixedHeight(kHeader); }

    std::function<void()> back;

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
        if (e->position().x() < kHeader && back)
            back();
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
    auto *bar = new Bar(theme, family);
    v->addWidget(bar);
    auto *stack = new QStackedWidget;
    v->addWidget(stack, 1);
    const auto scrolled = [&](QWidget *page) {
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
        scroll->setWidget(page);
        scroll->verticalScrollBar()->setSingleStep(40);
        stack->addWidget(scroll);
    };
    auto *list = new ServerList(theme, family);
    auto *settings = new ServerSettings(theme, family);
    scrolled(list);
    scrolled(settings);
    const auto showList = [stack, list] {
        stack->setCurrentIndex(0);
        // The name or the switch may have changed.
        list->refreshPrivate();
    };
    list->configure = [stack, settings](const QString &id) {
        settings->open(id);
        stack->setCurrentIndex(1);
    };
    settings->back = showList;
    auto *people = new AddPeople(theme, family, &window);
    settings->addPeople = [people](const QString &id) { people->open(id); };
    bar->back = [&window, stack, showList] {
        if (stack->currentIndex() == 1)
            showList();
        else
            window.close();
    };

    list->send = settings->send = people->send = [](const QJsonObject &o) {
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
            else if (o.contains(QLatin1String("settings"))) {
                if (!people->refused(o))
                    settings->receive(o);
            } else if (o.contains(QLatin1String("people")))
                people->found(o);
            else {
                list->receive(o);
                if (o.contains(QLatin1String("face")))
                    people->face(o.value(QLatin1String("face")).toString(), list->faceOf(o.value(QLatin1String("face")).toString()));
            }
        }
    });

    const QStringList wh = option("--size").split(QLatin1Char('x'));
    window.resize(wh.size() == 2 ? QSize(wh[0].toInt(), wh[1].toInt()) : QSize(1060, 860));
    window.show();
    list->start();
    return app.exec();
}

} // namespace intox
