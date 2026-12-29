<?php

declare(strict_types=1);

namespace App\Controllers;

/**
 * The default controller: it responds when the URL names no other one.
 */
final class Home
{
    /**
     * @return array<string, mixed>
     */
    public function index(): array
    {
        return [
            'controller' => self::class,
            'action' => 'index',
            'try' => [
                '/about' => 'no About controller exists, so this default one responds',
                '/api/v1/users/getUsers' => 'a method on a class in app/Controllers/Api/V1/Users.php',
                '/api/v1/users.php/getUsers' => 'the same -- the extension is optional',
                '/api/v1/users/getUser/2' => 'the trailing segment becomes the argument',
                '/about.html' => 'a static file, served without waking a worker',
                '/status.json' => 'the same, with a different content type',
                '/api/v1/ping.php' => 'the older shape: one file, one endpoint, no router',
            ],
        ];
    }

    /**
     * @return array<string, mixed>
     */
    public function about(): array
    {
        return [
            'controller' => self::class,
            'action' => 'about',
            'note' => 'reached as /about, because no About controller exists and the default one takes the segment as its action',
        ];
    }
}
