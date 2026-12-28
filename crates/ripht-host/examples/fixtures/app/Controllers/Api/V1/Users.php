<?php

declare(strict_types=1);

namespace App\Controllers\Api\V1;

/**
 * A plain controller class.
 *
 * There is no routing here, no dispatch loop, no base class, and nothing that
 * knows an HTTP request exists. The front controller found this file from the
 * URL, loaded the class, and called one of these methods with the leftover
 * path segments as arguments. That separation is the whole point of
 * auto-routing: the URL shape lives in one place, and a controller is just a
 * class.
 *
 * Reached as `/api/v1/users/...` from `app/Controllers/Api/V1/Users.php`.
 */
final class Users
{
    /**
     * @return array<string, mixed>
     */
    public function index(): array
    {
        return [
            'controller' => self::class,
            'action' => 'index',
            'note' => 'no action segment, so the default one ran',
        ];
    }

    /**
     * @return array<string, mixed>
     */
    public function getUsers(): array
    {
        return [
            'controller' => self::class,
            'action' => 'getUsers',
            'users' => [
                ['id' => 1, 'name' => 'ada'],
                ['id' => 2, 'name' => 'grace'],
            ],
        ];
    }

    /**
     * The segment after the action becomes this argument.
     *
     * @return array<string, mixed>
     */
    public function getUser(string $id): array
    {
        return [
            'controller' => self::class,
            'action' => 'getUser',
            'argument' => $id,
            'note' => 'the router passed the trailing segment straight in',
        ];
    }
}
